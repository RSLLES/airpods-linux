# airpods-linux

A minimalist daemon (vibe-coded with Claude) that makes AirPods Pro behave on Linux roughly as on a Mac, especially by handling the iPhone-laptop switching behavior. 
It uses Apple's AAP protocol over L2CAP (PSM 0x1001).
It also turns the high-quality mic stream the AirPods send over AAP into a PipeWire input, so calls no longer switch them to the headset profile.
Music, battery, and stem presses are handled by well-established libraries (PipeWire, WirePlumber and BlueZ).

At the time of writing, it has only been tested with my AirPods Pro 3 (firmware 9B47) and my laptop: Intel AX210, BlueZ 5.88, PipeWire 1.6.11, WirePlumber 0.5.19 and KDE Plasma 6.

## Setup
1. **Apple DeviceID.** Without it the AirPods refuse their multi-host features, so there's no switching.
   ```
   sudo sed -i.bak '/^\[General\]/a DeviceID = bluetooth:004C:0000:0000' /etc/bluetooth/main.conf
   sudo systemctl restart bluetooth
   bluetoothctl show | grep Modalias   # bluetooth:v004Cp0000d0000
   ```
2. **Pair**:
   - Keep the buds in the case with the lid open.
   - Double-tap the front of the case (Pro 3) until the light flashes white.
   - Pair and trust them from KDE's Bluetooth settings.
3. **Install** (needs `mpris-proxy`, in `bluez-utils` on Arch, `pw-cli`, and a C++ compiler for the AAC-ELD decoder):
   ```
   cargo install --path .
   systemctl --user link "$PWD/airpods.service"
   systemctl --user daemon-reload
   systemctl --user enable --now airpods
   ```
4. **Mic.** Stop WirePlumber from switching the AirPods to the headset profile. Then, with the AirPods connected, make their mic the default input once: WirePlumber remembers it, and falls back to another mic while they're away.
   ```
   wpctl settings --save bluetooth.autoswitch-to-headset-profile false
   pactl set-default-source airpods_mic
   ```

## Known issue
If music is playing when an app stops recording from the AirPods mic, the music may continue on one bud only. A pause of more than 5 s restores both.

## Logs
- `journalctl --user -u airpods` shows each AirPods report and what the daemon does about it, and warns when `mpris-proxy` isn't running.
- To see every packet, add `Environment=RUST_LOG=airpods=debug` with `systemctl --user edit airpods`.
