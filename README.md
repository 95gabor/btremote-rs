# btremote-rs

BLE HID (HOGP) peripheral that wakes an Android TV box (a Mi Box in an old,
no-HDMI-CEC TV) over Bluetooth, from Home Assistant — even when the box is in
standby with no network (its USB-ethernet adapter powers down, so WoL/ADB can't
reach it).

Runs on the **oneplus-enchilada** postmarketOS host (a Talos/k8s node), taking
the Bluetooth controller over the **raw HCI user channel** — no BlueZ/bluetoothd.
Built on the `bluetooth-host` crate
([crates.io](https://crates.io/crates/bluetooth-host) ·
[source](https://github.com/pulzar-net/bluetooth-bridge)).

## Why not BlueZ

BlueZ (as an external D-Bus GATT server) does **not** persist the bonded client's
CCCD subscription, and the Android TV caches GATT and won't re-subscribe on
reconnect — so after any `bluetoothd`/app restart or reboot, notifications stop
reaching the box until you **re-pair**. `bluetooth-host` persists both the bond
(LTK/IRK) and the per-bond CCCD to disk and restores them on reconnect, so wake
**survives a restart/reboot with no re-pairing**.

One gotcha handled here: the stack only writes CCCD on a *clean* disconnect
(which a kill/reboot skips), so this app persists CCCD proactively on every
`GattSubscription` event (`host.keys().update(id, |b| b.cccd = …)`).

## Build (cross, on an Apple-Silicon Mac via Docker — no toolchain on the node)

```sh
docker run --rm --platform linux/arm64 \
  -v "$PWD":/work -w /work -e CARGO_HOME=/work/.cargo-home \
  rust:alpine sh -c 'apk add --no-cache musl-dev; cargo build --release'
```

Produces a static `aarch64-unknown-linux-musl` binary at `target/release/btremote-rs`.

## Deploy (on the enchilada)

```sh
install -m755 target/release/btremote-rs /opt/btremote-rs/btremote-rs   # data dir: /opt/btremote-rs/data
install -m644 btremote-rs.service /etc/systemd/system/btremote-rs.service
systemctl disable --now bluetooth            # we own hci0 via the user channel
systemctl enable --now btremote-rs
```

The unit stops bluetoothd, `rfkill unblock`s, `btmgmt power off`s the controller
(via a `script` pty, required under systemd), then starts the binary (needs
CAP_NET_ADMIN / root). Identity is a stable static random address kept in
`/opt/btremote-rs/data/identity.json`.

## Pair (one-time)

Open `http://<host>:8723/` on a phone (live passkey page). On the TV add the
accessory **"HA TV Remote"**; it's DisplayOnly, so read the 6-digit passkey off
that page and type it on the TV (30 s SMP window).

## HTTP API (:8723) — used by Home Assistant

- `GET /send?type=consumer&code=power` — the wake/toggle (also `keyboard`/`system`)
- `GET /status` — JSON state (connected, encrypted, bonded, subscribed, bonds_stored)
- `GET /` — live passkey page

HA: a `rest_command` hits `/send`, wired into the TV `switch` so turning the TV
on BLE-wakes the box only when it's actually off (its `media_player` is
`unavailable`).

## HID profile

Keyboard (report id 1) + consumer control (id 2) + system (id 3). The wake is a
consumer "power" (usage `0x0030`). The report map / IDs match the device the TV
was first bonded to.

## Dependency note

`bluetooth-host`
([crates.io](https://crates.io/crates/bluetooth-host) ·
[github](https://github.com/pulzar-net/bluetooth-bridge)) is a young crate, but
it is the only Rust stack that does peripheral + SMP bonding + CCCD persistence
over the Linux HCI user channel — which is exactly what makes the reboot-proof
wake possible.
