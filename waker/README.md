# Solinear Waker

An always-on ESP32-S3 that joins your tailnet and wakes your sleeping PCs, so **Wake** in Solinear works from anywhere.

Solinear on your phone or another computer sends `wake <MAC> <PC name>` to the Waker over the tailnet (UDP 9). The Waker then broadcasts a Wake-on-LAN magic packet on its own Wi-Fi. Solinear learns each PC's network cards while the PC is online, so there's nothing to type in.

Built and tested on a **LilyGO T-Dongle-S3** (ESP32-S3, 16 MB flash, no PSRAM). Its screen shows the status (WI-FI…, LOG IN, READY, WAKING, SENT) and the last few events. Other ESP32-S3 boards should work without the screen code; one with PSRAM has more memory headroom.

## What the PC needs

- A **wired** network connection on the same network as the Waker. Waking over Wi-Fi rarely works on PCs.
- Wake-on-LAN switched on in the **BIOS** (on ASUS boards: Advanced → APM Configuration → *Power On By PCI-E* on, *ErP Ready* off).
- Wake-on-LAN switched on for the **network card** in Windows (Device Manager → the card → *Wake on Magic Packet*, and *Allow this device to wake the computer*).
- **Fast Startup off** if you want to wake it from shutdown, not just from sleep.

Power the Waker from a phone charger, not from the PC: many PCs cut USB power when they shut down.

## Build and flash

You need [ESP-IDF 5.3](https://docs.espressif.com/projects/esp-idf/en/v5.3/esp32s3/get-started/) and a checkout of [MicroLink](https://github.com/CamM2325/microlink) (an unofficial Tailscale client for ESP32).

```bash
cp sdkconfig.credentials.example sdkconfig.credentials   # then put your Wi-Fi name and password in it
export MICROLINK_DIR=/path/to/microlink
idf.py build
idf.py -p <port> flash
```

`sdkconfig.credentials` is git-ignored. To flash, hold the dongle's button while plugging it in; after flashing, unplug it and plug it in again.

On first start it shows `LOG IN` and prints a Tailscale login link on its USB serial console (`idf.py monitor`). Open the link and sign in with the **same account** as your other devices. Then, in the Tailscale admin console, turn off key expiry for `solinear-waker` so it stays signed in.

## Notes

- `CONFIG_ML_DERP_REGION` sets the Tailscale relay it uses when a direct path isn't possible. MicroLink doesn't pick the nearest one itself; the default here is 20 (Hong Kong). Set yours in `sdkconfig.defaults`.
- Without PSRAM, memory is tight: the 64 KB buffer for the tailnet's device list needs one free block that big, so the defaults keep Wi-Fi and TLS buffers small.
- `log` (UDP 9) answers with the uptime and the last events, and `ping` answers `solinear-waker 1`.
