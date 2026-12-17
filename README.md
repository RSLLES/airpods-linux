# airpods-linux

A minimalist daemon (vibe-coded with Claude) that makes AirPods Pro 3 behave on Linux roughly as on macOS.

It includes:
- pause/play when one bud is put/removed,
- interaction with another device (like an iPhone),
- and a high-quality mic stream, which includes noise reduction by [DeepFilterNet](https://github.com/Rikorose/DeepFilterNet), an equalizer, a de-esser and a peak limiter. 

Everything else (music, battery, and stem presses) is handled by well-established libraries (PipeWire, WirePlumber and BlueZ).

At the time of writing, I've only tested it with my AirPods Pro 3 (firmware 9B47) and my laptop: Intel AX210, BlueZ 5.88, PipeWire 1.6.11, WirePlumber 0.5.19 and KDE Plasma 6.

## Dependencies
- Rust (cargo) and a C++ compiler, to build the daemon and its mic decoder.
- PipeWire with WirePlumber, and `pactl` (`libpulse` on Arch).
- BlueZ's `mpris-proxy` (`bluez-utils` on Arch), for stem presses.

## Setup
1. **Add Apple DeviceID.** Without it the AirPods refuse their multi-host features, so there's no switching.
   ```
   sudo sed -i.bak '/^\[General\]/a DeviceID = bluetooth:004C:0000:0000' /etc/bluetooth/main.conf
   sudo systemctl restart bluetooth
   bluetoothctl show | grep Modalias   # bluetooth:v004Cp0000d0000
   ```
2. **Pair the AirPods.**
   - Keep the buds in the case with the lid open.
   - Double-tap the front of the case (Pro 3) until the light flashes white.
   - Pair and trust them from KDE's Bluetooth settings.
3. **Install the daemon.**
   ```
   cargo install --path .
   systemctl --user link "$PWD/airpods.service"
   systemctl --user daemon-reload
   systemctl --user enable --now airpods
   ```
4. **Set up the mic.** Stop WirePlumber from switching the AirPods to the headset profile (the low-quality mic), and make their high-quality mic the default input when connected:
   ```
   wpctl settings --save bluetooth.autoswitch-to-headset-profile false
   pactl set-default-source airpods_mic
   ```
   Apps can also record `airpods_mic_raw`, the same mic without noise reduction.

To check the daemon's logs, look at `journalctl --user -u airpods`.

## Known issues
- If music is playing when an app stops recording from the mic, the music continues on one bud only. A pause of more than 5 s restores both.
- In Firefox-based browsers (tested with Zen), call audio processing mutes the mic for seconds at a time in about half of the calls, which makes calls impractical. Chromium-based browsers work fine.
