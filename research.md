# AirPods Pro 3 on Linux (wall-e) — research notes, 2026-11-18

Laptop: Intel AX210 Bluetooth (wideband speech supported), BlueZ 5.88, PipeWire 1.6.11 +
WirePlumber 0.5.19 (AAC codec available), KDE Plasma 6. Nothing installed or changed yet.

**Bottom line:** no tested Linux setup matches the Mac yet. Every piece exists, mostly as
experimental or unmerged code, and nobody has tested them together.

## What I want

| Need | Linux today | Best lead |
|---|---|---|
| Seamless connect (AirPods out → laptop) | Possible via BLE case detection; needs BlueZ `Experimental = true` | LibrePods (official or fork) |
| Good music sound | Works: A2DP with AAC | Plain pairing |
| Noise control (ANC / Transparency / Adaptive) | Works | kAirPods (KDE widget), LibrePods, podctl |
| Mic for Zoom / Discord | Works but degraded: headset profile, mono 16 kHz (mSBC), music drops in quality while the mic is open | Experimental: LibrePods PR #655 |
| Smooth iPhone ↔ laptop switching | Experimental only; needs the Apple DeviceID trick | mhijazi1 fork, LibrePods PR #841 |

Not wanted: spatial audio, Find My, hearing aid.

## 1. Seamless switching with the iPhone

### How Apple does it (from Apple docs and measured macOS logs)
- The devices decide, not the AirPods. Each reports a score: 100 idle, 201 plain audio,
  301 media player ("Now Playing"), and calls highest. The device that starts audio takes
  the AirPods if its score is at least the owner's.
- Notifications and beeps never switch. Audio never switches away during a call.
- The owner keeps the AirPods after pausing. Nothing switches back automatically.
- The AirPods hold two connections at most; a third device drops the idle one.
- macOS Sequoia and later switches automatically; Sonoma only shows a "Connect" notification.
- iCloud only shares the pairing across Apple devices. The Mac obeys a Linux host's
  scores without iCloud.

Sources: [Apple support 104988](https://support.apple.com/en-us/104988) ·
[fork #257, macOS scores](https://github.com/mhijazi1/librepods/issues/257) ·
[fork #272, the rule](https://github.com/mhijazi1/librepods/issues/272) ·
[Apple patent US12075220](https://patents.google.com/patent/US12075220) ·
[protocol opcodes](https://github.com/librepods-org/librepods/blob/main/docs/opcodes.md) ·
[apple-wireshark dissector](https://github.com/pabloaul/apple-wireshark)

### Where Linux gets the scores
Linux has no native equivalent. The scores come from Apple's audio system: macOS
`audioaccessoryd` and the `AVAudioRoutingArbiter` API.
The mhijazi1 fork computes them from standard Linux signals
([`call_detect.rs`](https://github.com/mhijazi1/librepods/blob/linux-parity/linux-rust/src/call_detect.rs)):

| Score | Apple meaning | Linux signal used |
|---|---|---|
| 100 | idle | nothing playing |
| 200 | mic in use, no call | AirPods on the headset profile, no call stream |
| 201 | plain audio | PipeWire playback stream with role music/movie/video/game, or an app name (excludes notification/event sounds, monitors, virtual streams) |
| 301 | media ("Now Playing") | an MPRIS player reporting Playing (browsers, Spotify, mpv + plugin) |
| 501 | call | mic capture stream with `media.role` Communication/phone (WebRTC browsers, Discord and Zoom are said to set it) |

Limit: everything depends on apps tagging their streams. Without MPRIS an app reaches at most
201, so it can't take the AirPods from a playing iPhone. A call app that doesn't set the role
isn't seen as a call (inferred from the code, not tested).

### Linux implementations
- **[mhijazi1/librepods](https://github.com/mhijazi1/librepods)**, a personal fork (branch `linux-parity`). It implements Apple's scoring rules.
  - Measured: Linux takes from a playing iPhone in 0.06–0.6 s, and the iPhone takes back cleanly.
  - Audio moves back to the laptop's other output each time.
  - Not tested yet: calls during switching, Pro 3 (the tester has Pro 2), KDE (they use Hyprland), and the iPhone "Moved to…" banner.
  - Apps that don't report playback to the desktop (some games, some Electron apps) can't take the AirPods from a playing iPhone.
  - Mostly written by AI agents with one human tester; build from source (cargo). Read the code before running it.
  - Issues: [#172 tests](https://github.com/mhijazi1/librepods/issues/172) · [#161 routing](https://github.com/mhijazi1/librepods/issues/161) · [#187 banner](https://github.com/mhijazi1/librepods/issues/187) · [#197 non-MPRIS apps](https://github.com/mhijazi1/librepods/issues/197)
- **[LibrePods PR #841](https://github.com/librepods-org/librepods/pull/841)**, a draft. The author reports switching both ways with AirPods Pro 3 and an iPhone 17 Pro. Not reviewed yet.
- **[xatuke/handoff](https://github.com/xatuke/handoff)** (AUR `handoff-git`): a small claim-on-play daemon. Last commit 2025-11.
- Others, too early or GNOME-only: [Cymba](https://github.com/mstroecker/Cymba) ([#149](https://github.com/mstroecker/Cymba/issues/149)) · [EarPort](https://github.com/Anoryth/earport) · [airpods-macfeel](https://github.com/B-Divyesh/airpods-macfeel)

### The Apple DeviceID trick (required for switching)
- Add `DeviceID = bluetooth:004C:0000:0000` under `[General]` in `/etc/bluetooth/main.conf`.
- Restart Bluetooth, then remove and re-pair the AirPods.
- It applies to the whole Bluetooth adapter. To revert: remove the line, restart, re-pair.
- **Risk:** AirPods Pro 3 firmware 9A348 drops an "Apple" host about 40 s after connecting.
  The report is from Android; whether Linux is affected is unknown.
  [Issue #782](https://github.com/librepods-org/librepods/issues/782)
- **To do first:** check the firmware on the iPhone (Settings → AirPods → Version).

## 2. Microphone for calls
- **What the AirPods do vs what the Mac does:**
  - The mics are in the buds. The H2 chip reduces noise on the headset-profile mic only: the hi-res mic's AAP stream comes without it.
  - Apple's "Voice Isolation" for calls requires an Apple device: its machine learning runs "on the H2 chip in AirPods Pro and the paired iPhone, iPad, or Mac". [Apple Newsroom, June 2024](https://www.apple.com/newsroom/2024/06/airpods-introduce-convenient-ways-to-communicate-and-interact/)
  - The Mac's "Mic Mode" (Voice Isolation / Wide Spectrum) is a macOS feature that works with any mic. [Apple Mac help](https://support.apple.com/en-au/guide/mac-help/mchle82b42f0/13.0/mac/13.0)
  - On Linux, Discord's Krisp and Zoom's noise suppression do the same job.
- **The real gap is the Bluetooth link:**
  - Apple devices carry call audio in a better format (AAC-ELD).
  - Linux uses the headset profile: mono 16 kHz.
  - Check that it negotiates mSBC, not 8 kHz CVSD: `pactl list cards`.
  - Sources: [Arch forum (AX210 + mSBC)](https://bbs.archlinux.org/viewtopic.php?id=284615) · [Zorin forum, Pro 3](https://forum.zorin.com/t/airpods-pro-3-cannot-use-microphone-with-high-quality-audio-even-after-pipewire-setup/61360)
- **Experimental fix: [LibrePods PR #655](https://github.com/kavishdevar/librepods/pull/655).**
  - It reads Apple's high-quality mic stream while keeping stereo music, and appears as a mic input named `AirPods_HiRes_Mic`.
  - Works on Pro 3 (Fedora 44). Nobody has reported a Zoom or Discord test, and it doesn't work while EasyEffects runs. Unmerged.
- Cymba has a similar experimental mic, not yet tried on real AirPods.
- **WirePlumber option:** `wpctl settings --save bluetooth.autoswitch-to-headset-profile false`
  stops apps from switching to headset mode just by opening the mic.
  [KDE bug 514922](https://bugs.kde.org/show_bug.cgi?id=514922)

## 3. Controls (noise control, battery) — no switching
| App | Notes |
|---|---|
| [kAirPods](https://github.com/can1357/kAirPods) | Native Plasma 6 widget: battery, ANC, ear detection. Install script. |
| [LibrePods](https://github.com/librepods-org/librepods) | Official. The Linux Rust rewrite is unmerged ([PR #241](https://github.com/librepods-org/librepods/pull/241)). AUR `librepods` |
| [podctl](https://github.com/Rockykln/podctl) | Daemon, CLI, tray icon, case-open popup. AUR `podctl-bin` |
| [MagicPods Linux](https://github.com/steam3d/MagicPodsLinux) | Control centre. AUR `magicpods` |

## Plan
1. **Baseline (safe).**
   - Turn Bluetooth on, pair the AirPods, install kAirPods.
   - Check that music uses AAC, that ANC works, and that the mic uses mSBC.
   - Switching stays manual: KDE Bluetooth menu, or the iPhone's Control Centre.
2. **Mac-like experiment (reversible).**
   - Check the AirPods firmware, back up `main.conf`, add the DeviceID and `Experimental = true`, then re-pair.
   - Read the code, then build the fork or the #841 branch.
   - Test: Linux takes from the iPhone, the iPhone takes back, a Discord call.

## Phase 0 results (2026-11-19)
- **Firmware:** 9B47 (not the 9A348 of LibrePods #782).
- **DeviceID:** set in `/etc/bluetooth/main.conf` (original kept as `main.conf.bak`). The adapter reports `Modalias: bluetooth:v004Cp0000d0000`.
- **Pairing:** the AirPods (`F4:33:B7:02:77:38`) list the AAP UUID `74ec2172-…`.
  - Pairing mode on the Pro 3: buds in the case, lid open, double-tap the front of the case until the light flashes white.
- **Music:** A2DP AAC, 48 kHz stereo, both buds. A slight delay, normal for Bluetooth.
- **Mic:**
  - Opening the mic switches to the headset profile, and A2DP returns within 5 s of closing it.
  - The codec is **mSBC 16 kHz**, judged acceptable.
  - The AirPods offer LC3-24kHz (`AT+BAC=1,2,127,…`), but PipeWire 1.6.11 refuses codec 127: "bluetooth host adapter does not support USB ALT6". The AX210 does have alt setting 6 (`lsusb -v -d 8087:0032`).
  - **Cause:** the Apple DeviceID.
    - PipeWire reads the adapter's USB IDs from sysfs, then overwrites them with BlueZ's Modalias (`spa/plugins/bluez5/bluez5-dbus.c`, `adapter_update_props`).
    - It ignores only BlueZ's default `usb:1D6B:0246`, so LC3 worked before the DeviceID.
    - With `bluetooth:004C`, it skips the alt-6 probe and refuses LC3 (`backend-native.c`, `device_supports_codec`).
    - No setting gets around it; upstream master is unchanged.
  - **Upgrade path:** a one-line patch, `else if (spa_streq(key, "Modalias") && adapter->source_id != SOURCE_ID_USB)` in `adapter_update_props`.
    - It means rebuilding the `pipewire` package on every update until upstream takes it.
    - The same bug hides the per-adapter quirks (e.g. the MediaTek LC3 blocklist) whenever DeviceID is set, so it's worth reporting upstream.
- **Battery in KDE:** shown (100 %). The name reads "Romain’s AirPods Pro - Find My", as the AirPods report it; `bluetoothctl set-alias` renames it locally.
- **Stability:**
  - The first connection dropped after 32 s.
    - Cause: WirePlumber, running for 28 h, had its Bluetooth monitor loaded twice, as shown by the duplicate endpoint registrations and "Multiple sound server instances" warnings.
    - Its log shows the duplication building up every few hours, probably on suspend/resume.
  - After `systemctl --user restart wireplumber`: 6 min connected, no drop.
  - If drops return, restart WirePlumber first.
- **Two hosts:**
  - The AirPods hold the iPhone and the laptop together.
  - Moving audio between them works both ways: music on the iPhone, then YouTube on the laptop.
  - After a trip to the case, the AirPods reconnect to the iPhone only; the laptop needs a manual connect. Connect-on-play would close this gap.

## Stem presses (2026-12-07)
- **Transport:** the Pro 3 send presses over AVRCP, as separate Play, Pause, Next and Previous commands, never over AAP.
  - AAP has a press notification (opcode 0x19), but the AirPods send it only for the presses a host claims with control 0x39, a bitmask: 01 single, 02 double, 04 triple, 08 long. Source: LibrePods `AACPManager.kt`.
- **Laptop alone:** BlueZ turns presses into media keys, and KDE's `kded6` calls `Pause`/`Play` on the MPRIS player.
- **iPhone connected:** presses went to the iPhone, even while the laptop owned the AirPods and was streaming.
  - The iPhone resumed Spotify and took the AirPods; the daemon then paused the laptop, which looked like the press pausing the video.
- **Fix:** BlueZ's `mpris-proxy` registers the desktop's MPRIS players with BlueZ as AVRCP players.
  - Presses then went to the laptop while it held the AirPods, and to the iPhone while it did; three tries each.
  - That the AirPods pick the host reporting a player is inferred from this before/after, not documented.
- **Next/Previous:** nothing reached Helium on a single YouTube video, which reports `CanGoNext` and `CanGoPrevious` false.

## Drops on bud removal (2026-12-10)
- **Symptom:** taking a bud out sometimes disconnected the laptop, with "Connection reset by peer" on the AAP socket.
- **Cause, from btmon captures:**
  - One bud, the primary, holds the links to the hosts. The ear report (0x06) gives its state first, then the other bud's: 0 in ear, 1 out, 2 in case.
  - Taking out the primary makes the AirPods move the links to the other bud. They resend 0x08 (bud role: 01 left primary, 02 right primary) and their device descriptions, now with the other bud's serial.
  - The AirPods then often end the laptop's link themselves, with HCI reason 0x14 (Low Resources) or 0x15 (Power Off). The laptop sends nothing before.
  - Primary taken out: 4 times, 3 drops. Other bud: 7 times, no drop. With the daemon stopped (no AAP channel), the drops still happen, with 0x14.
  - Before one 0x15 drop, the laptop's status byte in the host list (0x2E) went from `02` to `00`, as before the drops of [LibrePods #782](https://github.com/librepods-org/librepods/issues/782).
- **Apple's design:** the new primary takes the old one's address, and "the role swap can be transparent to the companion device" ([US10142750B2](https://patents.google.com/patent/US10142750B2/en)).
  - Nobody documents the AirPods dropping a host after a swap, or what a Mac does to keep its link.
  - The [apple-wireshark](https://github.com/pabloaul/apple-wireshark/blob/HEAD/plugins/aacp/aacp_enums.lua) dissector guesses at "Bud Swap 2.0" opcodes (0x47–0x4A); none appear in these captures.
- **Apple hosts get dropped too:** a Mac evicted with 0x14 "reconnects by itself after about 45 s" ([mhijazi1/librepods #308](https://github.com/mhijazi1/librepods/issues/308)).
- **BlueZ doesn't reconnect:** `plugins/policy.c` retries only after a timeout or a local suspend, not when the remote ends the link.
- **While the laptop plays,** 6 removals alternating the buds caused no handover.
- **Fix:** the daemon reconnects 2 s after the AirPods end the session while a bud is in an ear.
  - Tried twice: the AAP session was open again 4–5 s after each drop.
- **Untested:** whether the drops happen without the Apple DeviceID.

## Hi-res mic (2026-12-10)
- **Protocol:** the daemon sends START (opcode 0x58) on its AAP channel. Within 0.3 s, the AirPods stream AAC-ELD frames, four per packet, until STOP.
- **Format:** mono, 480-sample frames, coded with the 48 kHz tables but sent at 133.35 frames/s, so 64,000 samples/s. FDK decoded 1,336 frames without error.
- **Quality, 10 s of reading each:**
  - bandwidth up to about 12 kHz, against 8 kHz for the headset profile's mSBC;
  - about 9 dB quieter (−40.2 vs −31.5 LUFS), so the daemon applies +12 dB: −25.3 LUFS, peaks at −6.8 dBFS. A look-ahead limiter keeps louder peaks under −1 dBFS.
- **Integration:** PipeWire's pipe-tunnel module reads the decoded audio from a FIFO and exposes it as the source `airpods_mic`, with 128 ms of buffer. Music stays on A2DP meanwhile.
- **Tested:**
  - a 5 min Visio call in Zen: the mic started and stopped with the call. Taking each bud out and back in caused no drop and no PipeWire error;
  - lid closed: the source left and came back with the AirPods, still the default input. With autoswitch off, the headset-profile input didn't come back;
  - `kill -9` under systemd: no leftover `pw-cli`, and exactly one `airpods_mic` after the restart.
- **Known issue:** if music plays when the stream stops, it continues on one bud only.
  - A Bluetooth gap of a few seconds restores both: pausing 10 s did, with the A2DP transport idle for 5 s. An immediate suspend and resume did not.
  - [LibrePods #888](https://github.com/librepods-org/librepods/pull/888) reports the same symptom; its short suspend works there, probably with AAC.
  - Stopping while music is idle, the usual end of a call, is fine.
- **Measured on** PipeWire 1.6.2 and WirePlumber 0.5.13, not the versions noted above. No AAC codec plugin is installed, so music used SBC.
- **Untested:** an incoming iPhone call while recording, calls longer than 5 min, Discord.
