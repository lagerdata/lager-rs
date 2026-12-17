# Box endpoints this crate still needs

This crate targets the Lager box HTTP API on port 9000 for instrument nets
(`/net/command`, `/supply/command`, `/battery/command`, `/usb/command`,
`/ble/command`, `/wifi/command`, `/blufi/command`, `/nets/list`, the `/uart`
and `/rtt` Socket.IO namespaces and the `/scope/<net>/ws` capture stream),
and the box **debug service on port 8765** for debug-probe nets.

This file is the work list for what a Rust test still cannot do that a
Python one on the box can. It has three parts: what is **open** (the box
has no HTTP route for it yet), what the box serves that the crate is
**planned** to pick up, and what is **not planned**, with the reason.

## Open: the box has no HTTP route yet

Each of these exists in the box's Python API but not on its HTTP API, so it
needs a box change first. The crate will pick each one up behind a `/status`
capability flag, so an older box answers `Error::UnsupportedByBox`.

- **Logic analyzer nets.** `lager logic` still runs over the `:5000`
  Python-exec path; there is no `logic` role on `/net/command`. Needed:
  channel setup, trigger, a single capture and protocol decode results.
- **Scope extended measurements, protocol triggers and bus decode.** The
  `scope` role covers the basic measurements, edge triggers, cursors and
  FFT, not the MSO5000's other measurements, its pulse/UART/I2C/SPI/CAN
  triggers or its bus decode.
- **Router client checks.** The router driver can report whether a client
  is connected and set client isolation, but neither is an action of the
  `router` role.
- **E-load trip status and error queue (GW Instek PEL-3000).** The Python
  API has `trip_status()`, the poll a test that relies on the load staying
  on needs (input state, the protection conditions active now and those
  latched since the previous poll, measured current and voltage), and
  `errors()`, the load's SCPI error queue. Neither is an action of the
  `eload` role. The conditions active now are already reachable: a
  PEL-3000 sends them as `protection` in `state` (`EloadState::protection`).
- **Scope single capture without a live view.** A Rigol MSO5000 net with no
  HDMI capture card paired is refused a stream ticket, so `Scope::capture`
  cannot fetch one capture from it, although the scope itself could answer.

## Planned: the box serves it, the crate does not wrap it yet

- **BLE sniffer `scan` and `rssi`** (box 0.68.0, lagerdata/lager-rs#82).
  `scan` lists the devices that advertise, with address, name, mean RSSI
  and decoded advertising data; `rssi` reports packets and mean, minimum
  and maximum RSSI per device, and the mean on channels 37, 38 and 39.
  The box runs both as sniffer jobs. The Python `BleSniffer` net has
  `scan()` and `rssi()`.

Every other route on port 9000 that a test or a setup script needs is
wrapped, or listed below as not planned. `LagerBox::bearer_token()` returns
the token to attach to a raw HTTP call against any other.

## Not planned

- **Rotation and actuate nets.** The `rotation` role is a Phidget encoder
  driver kept private in the Python API, and `actuate` moves a Dexarm to the
  position saved on the net, which `Arm` already reaches with its own
  moves.
- **YubiHSM echo, object info and key import.** The `hsm` net serves the
  operations its box-side adapter exposes. Key import would also carry a
  private key over the network. These stay in box-side Python.
- **Box-side defmt decoding.** RTT bytes come back raw; decode them on the
  host, where the ELF already is, with `defmt-print -e <elf>` or the
  `defmt-decoder` crate.

- **GDB, OpenOCD and J-Link sessions beyond flash, erase, reset, halt and
  memory reads.** `LagerBox::debug_tunnel()` hands back a TCP stream to any
  debug port, through the gateway on a gated box, which any GDB
  remote-protocol client can drive. The `debug_tunnel` example reads
  registers and writes memory that way. A typed GDB client is out of scope.
- **The `/supply` and `/battery` Socket.IO monitors**, and
  `GET /nets/state?stream=1` (NDJSON). `Supply::state()`,
  `Battery::state()` and `nets_state()` cover the reads; poll them.
- **The webcam per-stream `/api/*` servers.** `Webcam::url()` gives the
  stream; the per-stream servers are for the box's own viewer page. What a
  test needs from them, the box serves on `/net/command` since 0.70.0, and
  the crate wraps it there: the view (`view()` / `set_view()`), stills of
  part of the picture (`snapshot_with()`), recordings (`record()`) and the
  stream's state (`status_detail()`). Camera controls (exposure, focus,
  white balance) and capture modes stay on the per-stream servers.
- **`lager python` remote-script execution and job control** (submit,
  detach, reattach, kill). The crate exists to replace those box-side Python
  scripts with Rust running on the host, so driving them is a non-goal.
- **`GET /hello`.** It returns a fixed greeting; `health()` and `status()`
  carry the information.
- **Box-internal services:** the hardware service on `:8080` (`/invoke`,
  `/cache/*`, `/diagnose/dispatcher`) and the `:5000` job runner. They are implementation details
  behind the public API, not an API of their own.

## History

- Box 0.33.0 + crate 0.3: USB bus enumeration (`GET /usb/devices` →
  `usb_devices()`), box-side DFU (`POST /usb/dfu` → `dfu()`), and the box
  lock (`/lock`, `/lock/heartbeat`, `/unlock` → `lock()` and friends).
- Box 0.35.0 + crate 0.4: per-net safety limits
  (`PUT /nets/<name>/safety-limits` → `set_safety_limits()`) and
  bi-directional RTT (the `/rtt` namespace → `rtt_interactive()`, feature
  `rtt`).
- Crate 0.5, through box 0.43.0: USB `cycle` / `recover`, `nets_state()`,
  and per-connection debug scripts on `/debug/connect` (`ConnectOptions`).
- Crate 0.8, through box 0.60.0: scope, YubiHSM and custom-driver nets;
  `debug.halt()`; partial erase; flash and erase verdicts; probe-busy and
  safety refusals; probed status; webcam `snapshot`; arm acceleration; USB
  cycle outcomes; SPI/I2C achieved clock; `NetState::enabled`.
- Crate 0.9, everything the box already served:
  - Power: supply OCP/OVP with a setpoint and `set_mode()`, battery model
    files, e-load setpoints and energy totals as typed fields, solar `"n/a"`
    as `None`.
  - Comms: per-session UART serial settings, UART session listing and
    release, exact-name BLE scans and connect timeouts, WiFi on a chosen
    interface, BluFi name filtering and scan timeouts, the DFU timeout.
  - Debug: flash and erase options (`.JLinkScript`, verbose, evidence,
    speed, transport), the RTT timeout, reset and halt output, and the debug
    service's own health and status.
  - Typed methods for every scope and router action that was reachable only
    through `command()`.
  - Scope trace capture (`scope.capture()` / `scope.stream()`, feature
    `scope-trace`), over the WebSocket behind the box's `/scope` page.
  - Async UART, async interactive RTT and the async RTT log stream.
- Box 0.62.0 + crate 0.10: e-load input on/off, the battery ESR offset,
  supply OCP/OVP off, the ports USB `recover` re-powered, WiFi
  `disconnect`, BLE GATT read/write/notify/pair, BluFi op mode and custom
  data, `transport` on debug `connect`, and the new `dmm` role (bench
  multimeters).
- Crate 0.11, feature `admin`: saved-net create, rename and delete,
  net and box metadata, `/instruments/list`, `/bench`, custom drivers,
  `/binaries`, `/download-file`, custom-device assignment and `/diagnose/*`.
- Box 0.65.0 + crate 0.14: the `ble-sniffer` role (`start`, `job`, `stop`,
  `status`, `delete`), with `BleSniffer::download()` and `capture()` fetching
  the pcap through `/download-file` without the `admin` feature.
- Box 0.66.0 + crate 0.15, feature `admin`: gpio power-up levels
  (`PUT /nets/<name>/power-up` -> `set_power_up()`, `POST /nets/power-up` ->
  `power_up_plan()` and `apply_power_up()`, `/status` `netPowerUp` ->
  `BoxCapabilities::net_power_up`).
- Box 0.69.0 + crate 0.15: the `audio` role (`level`, `noise-floor`,
  `detect`, `wait-for-sound`, `wait-for-silence`, `record`).
- Box 0.70.0 + crate 0.17: the webcam `view` and `record` actions, the
  `snapshot` options (`region`, `center` with `zoom`, `full_res`,
  `max_size`, `grid`, `fresh`) and `status` with `detail`.
- Box 0.71.0 + crate (unreleased): the e-load `range` and `von` actions
  (`Eload::current_range()`, `set_current_range()`, `von()`, `set_von()`,
  `set_von_latch()`, GW Instek PEL-3000 only) and the PEL-3000 fields in
  `state` (`von`, `von_latch`, `current_range`, `protection`).
