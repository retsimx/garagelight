# garagelight — Pico W firmware (native Rust / embassy)

## Overview

The garage beam → lamp system: a beam breaks, the fact is published over BLE and
telemetry, and the lamp reacts. This repository is the **Pico W firmware**, written in
native Rust on `embassy-rp` for the RP2040. It provides a buildable, flashable firmware
with a CYW43439 radio bring-up (WiFi + BLE coexistence), an `embassy-boot-rp` A/B
bootloader and pinned flash partition table, DHT11 sampling, MQTT telemetry, and
over-the-air updates with a post-swap self-test and rollback.

This repository contains a single firmware: the native Rust project.

## Toolchain

The pinned channel, components and targets live in `rust-toolchain.toml`; the dependency
revisions live in `Cargo.toml` (`[patch.crates-io]`). `rustup show` installs the pinned
toolchain automatically on first use. If a bare-metal target is not yet present, add it
explicitly:

```sh
rustup target add thumbv6m-none-eabi
```

The three workspace crates are edition 2021.

## Layout

```
core/        pure host-testable policy: contract constants, value rules, budget math, layout
app/         firmware: no_std lib + production, bench and update test binaries
bootloader/  embassy-boot-rp A/B bootloader; owns boot2 and the pinned partition table
```

- `core/` (`garagelight-core`) is `#![cfg_attr(not(test), no_std)]` and depends on no
  hardware-facing crates, so its policy tests run on the host. It also holds the
  partition-layout constants (`core/src/layout.rs`).
- `app/` (`garagelight-app`) is a `#![no_std]` library (`app/src/lib.rs`: `blobs`,
  `logging`, `radio`, `secrets`, `update`) plus four binaries: the production
  `app/src/main.rs` (`garagelight-app`), the feature-gated bench binary
  `app/src/bin/radio_smoke.rs` (`radio_smoke`, enabled by `--features radio-smoke`), and the
  feature-gated update test binaries `app/src/bin/update_selftest.rs` (`update_selftest`) and
  `app/src/bin/update_image.rs` (`update_image`, enabled by `--features update-selftest`).
  Hardware dependencies are gated under
  `[target.'cfg(target_arch = "arm")'.dependencies]`. It links
  `link.x` only (never `link-rp.x`) and carries no boot2.
- `bootloader/` (`garagelight-bootloader`) is the `embassy-boot-rp` A/B bootloader. It
  links the stock `link-rp.x`, owns boot2, and swaps a pending DFU image into ACTIVE before
  booting ACTIVE. It is provisioned once over USB/SWD and is never updated OTA.

## Flash layout / partition table

The bootloader owns the pinned 2 MiB partition table. Both `bootloader/memory.x` and
`app/memory.x` carry the same table; `core/src/layout.rs` holds the constants with `const`
assertions, and host tests parse both linker scripts to catch drift.

| Region | Start | Size |
|---|---|---|
| BOOTLOADER | 0x10000000 | 24 KiB |
| ACTIVE | 0x10006000 | 780 KiB |
| DFU | 0x100C9000 | 784 KiB |
| STATE | 0x1018D000 | 4 KiB |
| spare | 0x1018E000 | ~456 KiB |

- **BOOTLOADER** — boot2 plus the 24 KiB bootloader window; USB/SWD-only to change.
- **ACTIVE** — the running application image (`garagelight-app`), linked here at 780 KiB.
- **DFU** — the staging slot, one erase page larger than ACTIVE (`DFU = ACTIVE + 1 page`).
- **STATE** — boot state and the swap-progress log. `embassy-boot` requires
  `2 + 4 × (ACTIVE pages)` write-size units (782 for 195 ACTIVE pages), well inside 4 KiB.
- **spare** — unused flash between STATE and the end of the 2 MiB part.

The `__bootloader_*` linker symbols are **flash-relative** (`ORIGIN(ACTIVE) - ORIGIN(BOOT2)`),
matching `embassy_rp::Flash` offsets from `FLASH_BASE = 0x1000_0000`; using the absolute
addresses from the table above would produce out-of-range partitions.

## Build

In a clean checkout, materialise the (gitignored) secrets file first — CI does the same:

```sh
cp app/secrets.example.rs app/src/secrets.rs
cargo build --release --target thumbv6m-none-eabi
```

The firmware version is the single bare integer in the repo-root `VERSION` file, which
`app/build.rs` reads and injects as `GARAGELIGHT_BUILD_VERSION`; the running firmware reports
it in the boot log. This release sets `VERSION` to `15`. The build fails if `VERSION` is
not a bare integer, or if `app/src/secrets.rs` is absent (the error names the `cp` above).

Measure the image against the 780 KiB (798,720 B) ACTIVE budget; CI enforces the same gate
(`cargo size` on `garagelight-app`, failing above 798,720 B):

```sh
cargo size --release --target thumbv6m-none-eabi -p garagelight-app
```

## Test

The host policy suite (contract ↔ `contract.toml`, byte-value rules, budget invariants, and
partition-layout ↔ `memory.x` drift):

```sh
cargo test -p garagelight-core --target x86_64-unknown-linux-gnu
```

The host target must be explicit because `.cargo/config.toml` sets a global
`[build] target = thumbv6m-none-eabi`; without the override the `toml`/`serde` dev-deps try
to compile for the bare-metal target and fail.

Firmware and radio behaviour have no host test; they are covered by the thumbv6m build and
the bench runbook below.

## Provision and flash (USB / SWD)

The `embassy-boot-rp` bootloader replaces the temporary/boot2 shim: it owns
boot2 and is what runs from the reset vector, so the shim is no longer needed once the
bootloader is provisioned. Flash the bootloader at `0x10000000`, then the ACTIVE application
at `0x10006000`; every later reset boots through the bootloader:

```sh
cargo build --release --target thumbv6m-none-eabi
probe-rs download --chip RP2040 target/thumbv6m-none-eabi/release/garagelight-bootloader
probe-rs download --chip RP2040 target/thumbv6m-none-eabi/release/garagelight-app
probe-rs reset --chip RP2040
```

Once the bootloader is provisioned, `probe-rs run` works for day-to-day app flashing when the
probe's reset line is wired: it downloads the app and resets the chip, the reset vector runs
the bootloader, and the bootloader loads ACTIVE. On a probe without the reset line wired, run
`probe-rs reset` and then a fresh `probe-rs attach` to stream RTT. Reflashing the app erases
only the sectors from `0x10006000` up, so the bootloader survives.

```sh
probe-rs run --chip RP2040 target/thumbv6m-none-eabi/release/garagelight-app
```

`.cargo/config.toml` sets `runner = "probe-rs run --chip RP2040"` for the bare-metal
target, so the equivalent shorthand works:

```sh
cargo run --release -p garagelight-app
```

The app logs over **UART0 (GP0 TX) at 115200** and defmt/RTT: version, hardware
`reset_reason`, persistent software `reboot_reason` (preserved across the bootloader in
`WATCHDOG_SCRATCH0`), and the four blob sizes. The `radio_smoke` bench binary runs the same
way.

### A/B update lifecycle

`app/src/update.rs` wraps `embassy_boot::FirmwareUpdater` with an app-side flash adapter that
feeds the shared 8 s watchdog on every erase, write and read (`main.rs` arms that same
watchdog as its first action). The lifecycle:

1. `prepare_update()` / `write_firmware()` stream the new image into **DFU**.
2. `mark_updated()` schedules the swap; on the **next reset** the bootloader copies DFU into
   ACTIVE and runs the new image.
3. The first boot of that image must call `mark_booted()` to confirm it. If it never does,
   the bootloader reverts to the previous image on the **next reset**.
4. `mark_dfu()` requests DFU mode on the next reset instead of booting: the bootloader resets
   into the ROM USB bootloader (BOOTSEL) (see Recovery).

Do **not** add application-side `pause_core1`/`resume_core1`: the `embassy-rp` flash driver
already parks both cores around each flash operation, and the app must not enable
`run-from-ram`.

### OTA protocol

`app/src/ota/` owns the DNS/TCP/TLS transport and the update task; the pure decision,
parsers and streaming session live in `core/src/ota/`. The device fetches three URLs, each a
`GET` with `Connection: close`, rooted at `{OTA_URL}/{OTA_PROJECT}/`:

| Request | Response body |
|---|---|
| `version` | the published version as a bare integer |
| `{version}.bin.sha256` | lowercase hex SHA-256 of the image (64 chars, optional trailing newline) |
| `{version}.bin` | the raw image for the ACTIVE slot |

Fetch order is `version` → `{version}.bin.sha256` → `{version}.bin`. An update is attempted
when the published version **differs** from the running `garagelight_app::VERSION`; a `404` on
any of the three is **transient** (logged, no retry loop — the next boot or `garagelight/reset`
trigger re-checks).

- **Transport** — `https` uses TLS 1.3 (`embedded-tls`). Certificate verification is
  **disabled** (`UnsecureProvider`): the session is encrypted but the server is not
  authenticated. `http://` is supported as a bench subset. `OTA_URL` may name a host (resolved
  by DNS) or an IPv4 literal (which skips DNS).
- **Auth** — HTTP Basic from `OTA_USER`/`OTA_PASSWORD`; the `Authorization` header is omitted
  when both are empty. Credentials are never logged.
- **Framing** — the server **must** send exactly one `Content-Length`. Chunked
  `Transfer-Encoding` is rejected, as are a missing or duplicate `Content-Length`.
- **Streaming bound** — the body is streamed in 4 KiB chunks and never buffered whole.
  `Content-Length` must be ≤ the 780 KiB ACTIVE slot and is checked **before any flash write**,
  so an oversize image touches no flash.
- **Verify and roll back** — the stream is hashed with SHA-256 as it is written to DFU; a
  mismatch aborts and nothing is marked. On success `mark_updated()` schedules the swap and the
  device resets, with the bootloader reverting if the new image does not confirm. SHA-256
  detects **accidental corruption only** — it is fetched from the same unauthenticated server,
  so it is not tamper detection.

### Post-swap self-test

After the bootloader swaps DFU into ACTIVE, the new image **self-tests before confirming**.
`get_state() == Swap` is true only on the first boot of a freshly swapped image, so the test
runs exactly once per update; every other boot returns immediately.

- **Mandatory (fail-closed)** — BLE advertising **and** the lamp subsystem applying the fact
  it holds. Missing either one fails the image.
- **Best-effort (log-only, never revert)** — WiFi association and MQTT connectivity. A good
  image booting during an AP/broker outage is still confirmed.
- **Deadline** — 30 s. The image confirms (`mark_booted()`) as soon as **both** mandatory
  conditions are seen; if the window expires first it resets, and the bootloader reverts to
  the previous image on the next reset.

The single `core::ota::self_test` function owns the policy and is host-tested; `app/src/selftest.rs`
is the thin adapter that samples the four subsystem flags. Expected log lines:

```
ota_selftest_start
ota_selftest ble=… lamp=… wifi=… mqtt=… verdict=…
ota_selftest_confirmed
ota_selftest_failed
ota_boot state=boot|revert|dfu_detach|error
```

The `selftest-fail-ble` Cargo feature forces the BLE condition false for the bench revert test.

### Release / OTA publishing

The published version is the single bare integer in the repo-root `VERSION` file. Bumping it
is an explicit repository commit; `deploy.sh` only reads `VERSION` and never increments it.

Release procedure — bump `VERSION`, commit, then deploy:

```sh
# edit VERSION, e.g. 12 -> 13
git add VERSION && git commit -m "release: VERSION 13"
./deploy.sh
```

`deploy.sh` is fully environment-driven. These are required (names only; no committed values):

| Variable | Meaning |
|---|---|
| `DEPLOY_PUBLISH_HOST` | `ssh`/`scp` target (e.g. `user@host`) |
| `DEPLOY_PUBLISH_PATH` | remote base directory (nginx firmware root, e.g. `/path/to/firmware`) |
| `DEPLOY_PROJECT` | remote project sub-directory (`OTA_PROJECT`, e.g. `garagelight`) |
| `DEPLOY_MQTT_BROKER` | broker host for the reset trigger (e.g. `broker`) |

These are optional, with their defaults:

| Variable | Default |
|---|---|
| `DEPLOY_MQTT_PORT` | unset — `mosquitto_pub`'s own (1883) |
| `DEPLOY_MQTT_USER` | unset (never echoed) |
| `DEPLOY_MQTT_PASSWORD` | unset (never echoed) |
| `DEPLOY_TRIGGER_TOPIC` | `garagelight/reset` |
| `DEPLOY_TRIGGER_PAYLOAD` | `reset` |

Example real run (placeholder values only):

```sh
DEPLOY_PUBLISH_HOST=user@host \
DEPLOY_PUBLISH_PATH=/path/to/firmware \
DEPLOY_PROJECT=garagelight \
DEPLOY_MQTT_BROKER=broker \
./deploy.sh
```

Targets must never be committed — this is a public repository. Instead of exporting the
variables, `deploy.sh` also loads an env file: `$SCRIPT_DIR/.env.deploy` if it exists, or
the path given by `DEPLOY_ENV_FILE`. Example `.env.deploy` (placeholders only):

```sh
DEPLOY_PUBLISH_HOST=user@host
DEPLOY_PUBLISH_PATH=/path/to/firmware
DEPLOY_PROJECT=garagelight
DEPLOY_MQTT_BROKER=broker
# optional
DEPLOY_MQTT_PORT=1883
DEPLOY_MQTT_USER=user
DEPLOY_MQTT_PASSWORD=secret
DEPLOY_TRIGGER_TOPIC=garagelight/reset
DEPLOY_TRIGGER_PAYLOAD=reset
```

`.env.deploy` is gitignored; restrict it to your user:

```sh
chmod 600 .env.deploy
```

Precedence: exported environment variables override values from the file, so
`DEPLOY_PROJECT=other ./deploy.sh` beats the file's `DEPLOY_PROJECT`.

Dry run — builds, extracts and hashes locally so the printed hash is real, but copies and
publishes nothing and does not trigger the device:

```sh
./deploy.sh --dry-run
```

Publish order is deliberate: build → extract the raw ACTIVE-slot image
(`rust-objcopy -O binary`) → SHA-256 → copy `${VERSION}.bin` and `${VERSION}.bin.sha256`,
then publish `version` **last** → prune older pairs → trigger the reset over MQTT. The device
only polls `version`, so publishing it last means a failed build or copy never advertises an
incomplete release.

After a successful publish the remote keeps the current pair and the immediately previous
pair, so a device that read the old `version` during a deploy is not stranded.

Prerequisite: `cargo-binutils`, which provides both `rust-objcopy` and `cargo size`:

```sh
cargo install cargo-binutils --locked
```

The remote host must have `bash` for the retention prune (`ssh … bash -s`). If `bash` is
absent the prune warns and is skipped; the release and the device trigger still complete.

Transition note: the pre-Rust artifacts that once occupied the same OTA path are retired,
so the device must already be running the Rust image (cutover).

## Recovery (BOOTSEL / UF2 and DFU)

**BOOTSEL / UF2 mass-storage recovery.** The RP2040 ROM bootloader is always available, even
when the flash contents are unusable:

1. Hold **BOOTSEL** while plugging in USB.
2. A mass-storage device named **`RPI-RP2`** appears.
3. Copy a `.uf2` image onto it; the board reboots.

Because the bootloader owns boot2 and lives at `0x10000000`, BOOTSEL recovers a board whose
ACTIVE image is bad.

**USB DFU escape hatch.** When OTA is unavailable but the application still runs, it can ask
the bootloader for USB DFU on the next reset via `app/src/update.rs`:

- `Updater::mark_dfu()` — request DFU mode on the next reset; the bootloader resets into the
  ROM USB bootloader (BOOTSEL, mounting as `RPI-RP2`) instead of booting ACTIVE.

This is deliberately kept: a device mounted out of easy reach needs a USB escape hatch that
does not depend on the OTA stack.

## CYW43 firmware blobs

Four proprietary Infineon/CYW43 files are needed. They are **never committed**; `app/build.rs`
fetches any missing file (and the licence) at build time into the gitignored
`app/cyw43-firmware/`.

| File | Role |
|---|---|
| `43439A0.bin` | WLAN firmware |
| `43439A0_btfw.bin` | Bluetooth firmware |
| `nvram_rp2040.bin` | Board NVRAM |
| `43439A0_clm.bin` | CLM |

The exact blob byte lengths are asserted in `app/build.rs` (`BLOB_SIZES`), alongside the
frozen source revision.

Licence: **Infineon Permissive Binary License**, fetched alongside the blobs as
`LICENSE-permissive-binary-license-1.0.txt`.

Recorded for (the blobs are shaped so these calls work unchanged):

```rust
cyw43::new_with_bluetooth(state, pwr, spi, WIFI_FW, BT_FW, NVRAM)
control.init(CLM)
```

WLAN + BT + NVRAM go through `new_with_bluetooth`; **CLM is loaded via the
`control.init(clm)` path**, not the constructor.

## Radio bring-up

`app/src/radio.rs` initialises the on-board CYW43439 combo radio once per boot and returns
the WiFi net driver, the `cyw43` control handle and the BLE controller:

- **PIO/SPI wiring** — power `PIN_23`, CS `PIN_25`, SPI data `PIN_24`, SPI clock `PIN_29`,
  `PIO0`, `DMA_CH0` + `DMA_CH1`. `cyw43-pio`'s `PioSpi` drives the bus through PIO0.
- **Four blobs** — WLAN, Bluetooth and NVRAM are passed to `cyw43::new_with_bluetooth`
  (the four aligned blobs in `app/src/blobs.rs`); CLM is loaded afterwards through
  `control.init(clm)`.
- **Power management off** — `PowerManagementMode::None`, logged as
  `radio power_management=none` (no DTIM-bounded sleep latency).
- **LED** — driven through the cyw43 GPIO API (`control.gpio_set(0, …)`), not `embassy-rp`
  GPIO.
- **BLE** — the Bluetooth driver is wrapped in
  `trouble_host::prelude::ExternalController` (the `BleController` type in
  `app/src/radio.rs`); the BLE layer builds the peripheral and GATT server on top of it.

Production `main.rs` initialises the radio, starts the BLE peripheral and GATT server via
`ble::spawn` (app/src/main.rs), brings up the onboard-LED control path
(app/src/main.rs), and **then** calls `net::spawn` (app/src/main.rs). `net::spawn`
builds the `embassy_net::Stack` over the net driver and spawns the runner and the
never-returning reconnect supervisor (app/src/net.rs), which joins the AP and
supervises the link. MQTT telemetry and OTA are layered on top.

### BLE peripheral / GATT

The BLE layer brings up the trouble-host BLE peripheral and GATT server. `main.rs` calls
`ble::spawn` immediately after `radio::init` and before the WiFi/net stack, so the control
path is independent of WiFi.

- **GATT contract** — `app/src/gatt.rs` defines the beam service from the shared contract:
  service `6a4c0001-b5a3-4f1e-9c2d-7e8f9a0b1c2d`, characteristic
  `6a4c0002-b5a3-4f1e-9c2d-7e8f9a0b1c2d` (`read` + `write` + `write_without_response`, 1 byte:
  `0x00` intact / `0x01` broken, initial `0x00`). The UUIDs and value rules come from
  `contract.toml` via `core/src/contract.rs`.
- **Advertising** — `app/src/ble.rs` advertises as `glgt` (connectable scannable
  undirected), interval 30 ms, with the 128-bit service UUID in the advertising data and
  appearance `GENERIC_POWER_DEVICE`. After a disconnect it re-advertises automatically.
- **Write handling** — a valid ATT Write Command (beam edges and resync) is accepted and posted
  with no application reply. A valid ATT Write Request is the acknowledged steady-state keepalive:
  it is posted to the lamp, applied before an ATT Write Response is sent, and the ACK timeout is
  bounded by the garagebeam contract at `3000 ms` (`KEEPALIVE_TIMEOUT_MS`), before the 10 s
  keepalive interval and 30 s write leash. Wrong-length requests reject with
  `INVALID_ATTRIBUTE_VALUE_LENGTH`; invalid one-byte request values reject with `UNLIKELY_ERROR`.
  Invalid Write Commands are consumed with `accept_unprocessed` and make no lamp-state change.
- **Latest state** — valid facts and link-loss state use a critical-section latest-state slot plus
  a `Signal` in `app/src/lamp.rs`; stale facts cannot fill or block a queue. `lamp_applied` is
  counted only after the lamp owner drives GPIO28 for the fact.
- **Not done** — the peripheral never initiates a connection-parameter update, and there is
  no pairing, encryption or bonding.

### Lamp control path

drives the lamp on GPIO28 from the validated beam fact and owns the "state unknown"
fault indication.

- **Mapping** — `0x01` (broken) lights the lamp, `0x00` (intact) darkens it.
- **Fault pattern** — a 2 s cycle, ~85 % lit (`1500` on / `150` off / `200` on / `150` off
  ms, 1 flash/s), shown at boot, on link loss (≤ 1 s supervision timeout) and on a 30 s
  write-leash while connected. `app/src/lamp.rs` consumes latest facts and link-loss state and
  keeps the leash current with the lamp task's tick loop.
- **Single owner** — one state machine (`core/src/lamp.rs`, pure, host-tested with an
  injected clock) owns GPIO28 and consumes every event in `app/src/lamp.rs`.
- **High-priority apply** — the lamp owner runs on an `InterruptExecutor` (`SWI_IRQ_0`,
  `Priority::P2`) so fact application preempts the radio runner. It uses 20 ms ticks while a
  fault is active and 1 s ticks while the lamp is live, with no separate timer task or second
  GPIO28 writer.
- **Polarity unverified** — `LAMP_ON_LEVEL` (`true`, active-high) is a single constant; no
  lamp is attached to the prototype, so the wiring polarity is confirmed at cutover.

### WiFi station, DNS, and health supervision

The network supervisor joins the AP and reconnects it as needed; 3 consecutive MQTT
connect/session failures wake the supervisor via `net::request_rejoin()` to leave and
immediately rejoin on dead-but-associated links. `embassy-net` is built **without the
`dns` feature**, so the configured `MQTT_BROKER` is an **IP literal**, not a hostname. The
OTA transport enables `dns` and resolves `OTA_URL` when it names a host; an IPv4 literal
is still accepted and skips DNS. `MQTT_BROKER` remains an IP literal.

`watchdog_task` (`app/src/main.rs`) feeds the 8 s hardware watchdog every 100 ms and
evaluates `garagelight_core::HealthMonitor` (`core/src/health.rs`) every ~1 s. A full
RP2040 chip reset (`Watchdog::trigger_reset()`, recording `RebootReason` in
`WATCHDOG_SCRATCH0`) is triggered on a boot init timeout (`60 s`), continuous BLE
controller/advertise error (`60 s`; idle advertising never triggers), core1 sensor loop
stall (`120 s`), or sustained no-IP / MQTT outage (`600 s`), and is suppressed while an
OTA flash write is in progress.

### MQTT telemetry

The telemetry task publishes the DHT11 sample to the configured broker and subscribes to a
reset topic. `app/src/telemetry.rs` runs one task on core0, spawned after `net::spawn`
(app/src/main.rs). Transient broker or WiFi outages retry in the background without
resetting, while a sustained `600 s` outage without confirmed MQTT liveness triggers a
bounded watchdog reset.

- **Session** — a per-device client id derived from the WiFi MAC, keepalive 60 s
  (`core/src/telemetry.rs`), no last-will, no auth and no TLS.
- **Broker** — the `MQTT_BROKER` secret is a compile-time constant (fixed at startup) parsed
  on each connect attempt as an IPv4 literal with an optional `mqtt://` scheme and optional
  `:port` defaulting to 1883 (`core/src/telemetry.rs`). It accepts
  `mqtt://IP:1883`, `IP:1883`, or a plain `IP`. Hostnames are rejected because the firmware
  has no DNS; the example value is `mqtt://CHANGE_ME:1883`.
- **Publish** — the unchanged topic `garage/temperature` (from `contract.toml` via
  `core/src/contract.rs`) keeps payload `{"temp": <int>, "humidity": <int>, "version": <int>}`
  (`core/src/telemetry.rs`), **QoS 0**, published once per fresh DHT11 sample (every
  15 s; `core/src/sensor.rs`). A failed sensor read signals nothing and is not published.
  For this release the `version` value is `15` from `garagelight_app::VERSION`.
- **Diagnostics** — independent topic `garagelight/diag` publishes compact JSON **QoS 0**,
  immediately after a usable MQTT session and every `60 s`, and immediately when
  `fault_entries` changes. The exact fields are `v`, `up_s`, `rx`, `app`, `flt`, `why`,
  `ble_err`, `rst`, `reb`, `pg`, `ag`, `lp`, and `to` (plus `lf`, `lpg`, `lag`, `li`, `lt` — the last supervised-fault snapshot persisted across the reset — once one exists); `v` is `garagelight_app::VERSION` (15 in this release),
  `why` is `boot|link_down|leash|none`; `pg`/`ag` are the posted/applied lamp-fact generations (low 32 bits), `lp` counts lamp-task loop iterations and `to` counts timed-out lamp-apply waits; and reset/reboot strings are allow-listed. Payloads
  are bounded to 336 bytes and are not retained.
- **Subscribe** — `garagelight/reset` (`core/src/telemetry.rs`); any message on that
  exact topic logs `mqtt_reset_received` and calls `update::request_check()`
  (`app/src/update.rs`), which logs `ota_check_requested` and triggers an OTA check via
  `ota::trigger()`.
- **Reconnect** — application-supervised: each attempt opens a fresh `TcpSocket` (with
  15 s TCP keepalive and 45 s TCP timeout), bounds `subscribe`/`publish` with 10 s async
  timeouts, and backs off 1 s doubling to a 60 s ceiling (`app/src/telemetry.rs`). A
  fresh `Connected` broker session re-subscribes; a resumed `Reconnected` session keeps the
  broker-side subscription. A transient broker restart resumes with no device reboot; 3
  consecutive failures request an immediate WiFi rejoin.
- **Buffers** — `rx = 256` holds the largest inbound packet (a `garagelight/reset` publish);
  `tx = 512` holds the CONNECT workspace plus the retained SUBSCRIBE plus a QoS-0 encode and
  reconnect headroom; TCP rx/tx are 512 each (`app/src/telemetry.rs`). `minimq` is
  pinned exactly in `Cargo.toml` and no dependency was added: `embassy-net`'s
  `TcpSocket` already implements the `embedded-io-async` traits.

**Two deliberate design choices:**

- QoS 1 → **QoS 0** — the sample is periodic and loss-tolerant.
- `minimq` is an **MQTT v5** client, so the broker must speak MQTT v5
  (**mosquitto ≥ 1.6**); a v4-only broker will refuse the connect.

**Bench verification.** With the device joined and `MQTT_BROKER` pointing at
`<broker>`:

```sh
# Observe the unchanged ~15 s temperature cadence and payload.
mosquitto_sub -h <broker> -t garage/temperature -v -V mqttv5

# Observe the 60 s / fault-change compact diagnostic payload.
mosquitto_sub -h <broker> -t garagelight/diag -v -V mqttv5

# Trigger the reset path; the device log then shows
# mqtt_reset_received and ota_check_requested.
mosquitto_pub -h <broker> -t garagelight/reset -m reset
```

Restart mosquitto and confirm the device reconnects, re-subscribes and resumes publishing
with no reboot.

The MQTT v5 connect, the live ~15 s cadence, and the broker-restart recovery are **bench-only
gates not covered by CI**.

### Dependency note — one embassy source

The workspace `[patch.crates-io]` pins **`embassy-net-driver` only** to the same embassy
revision as `cyw43`; `embassy-net` itself stays on the crates.io release (smoltcp).
Without the driver patch, `cyw43::NetDriver` implements the git `embassy-net-driver` trait
while crates.io `embassy-net` expects its own registry copy, so `embassy_net::Stack` fails
to type-check with `E0277` ("multiple different versions of crate `embassy_net_driver`").
Patching only the driver crate unifies both halves on one driver trait, which is the
smallest change that compiles. Patching `embassy-net` too would needlessly swap the whole
network backend to the git rev's `xarxa` stack.

The BLE stack versions are pinned by `Cargo.lock`, resolved from the workspace
requirements in `Cargo.toml`.

## Bench / hardware verification runbook

The radio path is hardware-only; verification is an L3 bench run. A spare Pico W is flashed
with the Raspberry Pi `debugprobe` firmware and wired as the SWD probe for the target.

**Flash the probe**

1. Download `debugprobe_on_pico.uf2` from
   <https://github.com/raspberrypi/debugprobe/releases> — the releases have no Pico W
   build; the Pico build works unchanged on a Pico W.
2. Hold **BOOTSEL**, plug the probe Pico W into USB; a `RPI-RP2` volume appears.
3. Drag `debugprobe_on_pico.uf2` onto the `RPI-RP2` volume.

The probe enumerates as `2e8a:000c  Raspberry Pi Debugprobe on Pico (CMSIS-DAP)` with a
`ttyACM0` UART bridge. On a Pico W its onboard LED stays dark — the Pico build drives GP25,
which is the wireless CS on a W, and the W LED sits behind the wireless chip. That is
expected, not a fault.

**Wiring (probe → target)**

| Probe (debugprobe) | Target (Pico W) |
|---|---|
| GP2 | SWCLK |
| GP3 | SWDIO |
| GND | GND |
| GP4 (UART TX) | GP1 (UART RX) — optional UART bridge |
| GP5 (UART RX) | GP0 (UART TX) — optional UART bridge |

Power the target from its own USB and share GND with the probe.

**Install probe-rs**

```sh
cargo install probe-rs-tools --locked
```

On Linux, non-root probe access may need udev rules (see the `probe-rs` docs; `udevadm`
confirms the device is visible).

**Build and run**

Provision the bootloader once with the *Provision and flash* commands above, then run
the bench binary — a normal reset boots ACTIVE through the bootloader. If the probe's reset
line is not wired, use `probe-rs reset` then a fresh `probe-rs attach` to stream RTT:

```sh
cargo build --release --target thumbv6m-none-eabi --features radio-smoke --bin radio_smoke
probe-rs run --chip RP2040 target/thumbv6m-none-eabi/release/radio_smoke
```

The/`scripts/boot2_shim.py` workaround is superseded by the real bootloader and is
no longer used. If the bench board is blank, flash the bootloader and the ACTIVE app first as
in *Provision and flash*.

(`cargo run --release -p garagelight-app --features radio-smoke --bin radio_smoke` is the
shorthand — the `.cargo/config.toml` runner already passes `--chip RP2040`.)

**Expected pass evidence** (`radio_smoke`, on defmt/RTT and UART0 GP0/GP1 at 115200):

- `led on` / `led off` — the cyw43 GPIO LED toggles.
- `wifi_ssid=…` lines and `wifi_scan ssids=N` with **N ≥ 1** — the WiFi driver scanned
  through the shared PIO/SPI bus.
- `ble_hci_ok company_identifier=… lmp_subversion=… hci_version=…` — the Bluetooth blob
  loaded and the controller answered HCI.
- `coexistence wifi=up ble=up` — WiFi and BLE are both live in the one image.

A radio-silent bench returns `wifi_scan ssids=0` and `coexistence wifi=down ble=up`; repeat
the run near an AP to obtain the N ≥ 1 pass signal. L3 pass is recorded only from captured
output of this run.

## CI

`.github/workflows/ci.yml` runs on push and pull request:

- **host** — `cargo fmt --all --check`; `cargo clippy -p garagelight-core --all-targets
  --target x86_64-unknown-linux-gnu -- -D warnings`; `cargo test -p garagelight-core
  --target x86_64-unknown-linux-gnu` (the explicit host target is required — see Test).
- **firmware** — copies `app/secrets.example.rs` to `app/src/secrets.rs`; `cargo clippy
  --workspace --target thumbv6m-none-eabi -- -D warnings`; `cargo build --release --target
  thumbv6m-none-eabi --workspace`; clippies and release-builds the feature-gated
  `radio_smoke` bench (`--features radio-smoke --bin radio_smoke`) so it cannot rot;
  asserts exactly one `bt-hci`; and runs the `cargo size` gate on `garagelight-app`,
  failing above 798,720 B.
- **contract** — fetches
  `https://raw.githubusercontent.com/retsimx/garagebeam/main/contract.toml` and compares it
  byte-for-byte with the local `contract.toml`, failing on any difference. While the sibling
  mirror does not exist the raw fetch 404s, so the job emits a warning and skips; it
  hard-fails automatically once the file lands.

## Contract

`contract.toml` is the shared BLE GATT / connection / telemetry contract. It is vendored
byte-identically in the sibling `retsimx/garagebeam` repository. The `core` crate
holds the constants and a host test asserts each of them against the file; CI additionally
checks cross-repo byte equality.

