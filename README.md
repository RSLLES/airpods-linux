# airpods-linux

A small daemon and CLI that make AirPods Pro behave on Linux roughly as on a Mac: noise control from the command line, and iPhone ↔ laptop switching by Apple's rules. It speaks Apple's AAP protocol over L2CAP (PSM 0x1001).

PipeWire, WirePlumber and BlueZ already handle the rest:
- music over A2DP AAC;
- the mic over the headset profile, switched on while an app records;
- battery in the KDE Bluetooth applet;
- stem presses (play/pause, next, previous), through BlueZ's `mpris-proxy`, which `airpods.service` starts. It reports the desktop's players to the AirPods; without it, they send presses to the iPhone whenever it's connected.

Tested with AirPods Pro 3 (firmware 9B47), an Intel AX210, BlueZ 5.88, PipeWire 1.6.11, WirePlumber 0.5.19 and KDE Plasma 6.

## Setup
1. **Bluetooth on:** `rfkill unblock bluetooth && bluetoothctl power on`.
2. **Apple DeviceID.** Without it the AirPods refuse their multi-host features, so there's no switching.
   ```
   sudo sed -i.bak '/^\[General\]/a DeviceID = bluetooth:004C:0000:0000' /etc/bluetooth/main.conf
   sudo systemctl restart bluetooth
   bluetoothctl show | grep Modalias   # bluetooth:v004Cp0000d0000
   ```
   The daemon refuses to start without it, and says how to set it.
3. **Pair**, after setting the DeviceID.
   - Keep the buds in the case with the lid open.
   - Double-tap the front of the case (Pro 3), or hold the setup button (older models), until the light flashes white.
   - Pair and trust them from KDE's Bluetooth settings.
4. **Install** (needs `mpris-proxy`, in `bluez-utils` on Arch):
   ```
   cargo install --path .
   systemctl --user link "$PWD/airpods.service"
   systemctl --user daemon-reload
   systemctl --user enable --now airpods
   ```

To revert: remove the `DeviceID` line, restart bluetooth, re-pair.

## Usage
```
airpods status
airpods noise anc|transparency|adaptive|off
```
- The binary is `~/.cargo/bin/airpods`; add `~/.cargo/bin` to your `PATH`, or use the full path.
- `noise` exits non-zero if the AirPods don't confirm. In testing they refused `off`; enabling "Off" among the AirPods' listening modes on the iPhone should allow it.
- KDE shortcut: System Settings → Keyboard → Shortcuts → Add New → Command, e.g. `~/.cargo/bin/airpods noise anc`.
- `status` ends with a warning when `mpris-proxy` isn't running.
- Logs: `journalctl --user -u airpods`. To see every packet, add `Environment=RUST_LOG=airpods=debug` with `systemctl --user edit airpods`.

## How switching works
Each device tells the others its audio category: 100 idle, 301 media playing, 501 call.
- **Take:** the laptop takes the AirPods when it starts media or a call, if its category is at least the current owner's and a bud is in an ear.
  - It never takes during an iPhone call.
  - It also takes when the AirPods connect while the laptop is already playing.
- **Give up:** when the iPhone asks for them, the laptop releases them and pauses its players, unless it's in a call.
- **No take-back:** pausing never gives them back; nothing switches back on its own.
- **Ear detection:** taking a bud out pauses the laptop's players while the AirPods play its media, and putting it back resumes them. There's no resume if both buds came out, the iPhone took the AirPods, or the laptop played something meanwhile.
- **Signals:**
  - "Playing" means an MPRIS player reports `Playing`.
  - "In a call" means any app records from a microphone. Browsers don't tag call audio, so any mic recording counts.

## Known limitations
- **Laptop sounds steal the AirPods.** While the iPhone holds them, any sound the laptop plays (a notification too) makes the AirPods switch to the laptop and the iPhone pause. The AirPods do this on their own; mute laptop notification sounds if it bothers you.
- **Calls:**
  - A call joined with the mic muted records nothing, so it counts as media, not a call, and the iPhone can take the AirPods.
  - In the browser's device list, pick the AirPods mic or the laptop mic, not "Monitor of … AirPods Pro". The monitor records what the laptop plays, and doesn't count as a call.
  - Music the iPhone starts during a laptop call plays on its speaker and stays there afterwards (iOS doesn't retry); restart it, or pick the AirPods in Control Centre.
- **"Playing" comes from MPRIS alone:**
  - Apps without MPRIS (some games, some Electron apps) never take the AirPods.
  - Spotify Connect and KDE Connect players can report playing while nothing plays here.
- **Next and previous** (double and triple press) do nothing in a player that says it can't skip, such as Helium on a single YouTube video.
- **Reconnecting:** after a trip to the case, the AirPods reconnect to the iPhone only; connect the laptop from KDE.
- **Mic quality: mSBC 16 kHz.**
  - The AirPods offer LC3 24 kHz, but PipeWire refuses it while the Apple DeviceID is set, which this setup requires. Details in `research.md`.
- **Drops:** WirePlumber may load its Bluetooth monitor twice after many suspend/resume cycles ("Multiple sound server instances" in its log), and the AirPods then drop within a minute. Fix: `systemctl --user restart wireplumber`.

## Upgrade paths
- **LC3 mic:** a one-line PipeWire patch (see `research.md`).
- **Hi-res AAP mic:** LibrePods PR #655.
- **Connect-on-play:** connect the AirPods when the laptop starts playing. It needs a way to tell whether they are in your ears first.
- **Keep laptop sounds off the AirPods** while the iPhone holds them: switch the card profile off, or use a silent stand-in output.
