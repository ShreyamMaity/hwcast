# Writing a hwcast mod

A mod is any program that reads hwcast's live data and does something with it. hwcast does not load plugins: mods run as their own process (or service), connect over HTTP and never need admin rights or access to hardware sensors.

Want an AI agent to read hwcast instead of a program? Use the built-in MCP server described in [mcp.md](mcp.md).

## Endpoints

| Endpoint | Returns |
|---|---|
| `GET /events` | A Server-Sent Events stream. One `data: {json}` line per second |
| `GET /api/now` | One JSON snapshot, the same shape as a stream event |

The default address is `http://127.0.0.1:8340`. Mods running on the same PC should use `127.0.0.1`, which is always allowed. Remote mods need their address inside the `allow` list in hwcast's `config.json`.

Sensors are read only while at least one client is connected, so a mod that keeps `/events` open keeps hwcast sampling. Reconnect on your own if the stream drops (for example when hwcast restarts after an update); a few seconds of delay is enough.

## Snapshot format

Every snapshot carries `"api": 1`. Fields may be added at any time without changing the number. Renaming or removing a field, or changing its unit, bumps it. Check it and ignore keys you do not know.

| Field | Meaning |
|---|---|
| `api` | Snapshot schema version (currently `1`) |
| `t` | Unix time in milliseconds |
| `host` | Computer name |
| `board.name`, `board.profile` | Motherboard and the sensor profile in use |
| `cpu.name` | CPU model |
| `cpu.load` | Total CPU load, percent |
| `cpu.cores[]` | Per logical core load, percent |
| `cpu.tctl` | CPU temperature, degrees C: Tctl on AMD, package temperature on Intel (`null` when unavailable) |
| `cpu.ccds[]` | Per CCD temperature, degrees C (AMD) |
| `cpu.power_w` | Package power, watts (AMD and Intel; may be `null`) |
| `cpu.tj_max` | Temperature the CPU throttles at, degrees C (Intel; `null` on AMD). The dashboard warns at `tj_max - 15` and turns red at `tj_max - 5` |
| `mem.used_gb`, `mem.total_gb` | Physical RAM |
| `mem.commit_used_gb`, `mem.commit_total_gb` | Commit charge |
| `mem.pagefile_used_gb`, `mem.pagefile_size_gb`, `mem.pagefile_peak_gb` | Page file |
| `gpus[]` | One entry per GPU, empty when there is none: NVIDIA cards first, then AMD Radeon cards |
| `gpus[].index` | NVIDIA: NVML index, same as `nvidia-smi`. AMD cards are numbered after the NVIDIA ones |
| `gpus[].vendor` | `"nvidia"` or `"amd"` |
| `gpus[].name`, `temp`, `util`, `mem_util` | Model, degrees C, core load percent, memory controller load percent |
| `gpus[].hotspot`, `mem_temp` | Hotspot and memory junction temperature, degrees C (`null` when the card does not report them, for example GDDR7 memory) |
| `gpus[].power_w`, `power_limit_w`, `clock_mhz` | Power, limit, core clock (AMD: board power, no limit, so `power_limit_w` is `null`) |
| `gpus[].fan_pct`, `fan_rpm` | Fan speed in percent and RPM, the fastest fan channel on the card |
| `gpus[].vram_used_gb`, `vram_total_gb` | Video memory |
| `gpus[].enc`, `dec`, `pcie_gen`, `pcie_width`, `throttle` | NVIDIA only: encoder and decoder load in percent, PCIe link generation and width, and why the clocks are held back (`null` when they are not) |
| `gpus[].bus` | PCI bus number of the card |
| `gpus[].procs[]` | Processes on this card, largest first (at most 16, plus any that are busy): `pid`, `name`, `kind` (`ai`, `app`, `vm`, `browser`, `compositor`, `system`), `tags[]` (loaded runtimes), `vram_gb`, `shared_gb` (GPU memory in system RAM), `commit_gb`, `paged_gb` (estimate), `util` (percent), `engines[]` (`[name, percent]`). Refreshed every two seconds. Missing when Windows offers no counters for the card; then `procs_note` says why |
| `gpus[].procs[].model` | For a process holding a model: `name`, `confirmed`, `how` (the evidence), `kind`, `file_gb`, and for GGUF files `arch`, `quant`, `layers`, `gpu_layers`, `ctx`, plus the estimates `weights_gb`, `kv_gb`, `other_gb` when they fit. See [gpu-processes.md](gpu-processes.md) |
| `gpus[].procs[].server` | Only with Live model stats on: what the model server reports (`via`, `busy`, `slots`, `waiting`, `tok_s`, `kv_pct`, `ctx`, `sleeping`, or `models[]` for Ollama) |
| `gpus[].proc_kinds`, `procs_vram_gb`, `procs_shared_gb` | VRAM by kind of process, and the totals over all processes on the card |
| `disks[]` | One entry per physical drive (virtual disks are left out) |
| `disks[].n`, `model`, `bus`, `kind`, `size_gb` | Windows drive number (`\\.\PhysicalDriveN`), model, bus (`NVMe`, `SATA`, `USB`, ...), `nvme`, `ssd`, `hdd` or `disk`, size in GB |
| `disks[].temp`, `temp_warn`, `temp_crit` | Temperature and the drive's own warning and critical limits, degrees C. Read every 10 seconds |
| `disks[].health_pct`, `status`, `issues[]`, `health_source` | Percent of rated life left (NVMe and SATA SSDs, `null` for hard drives), `good`, `caution` or `bad`, plain-language problems, and where health came from (`nvme` or `smart`). Read once a minute |
| `disks[].hours`, `written_tb`, `read_tb`, `spare_pct` | Power-on hours; data written and read and spare blocks (NVMe only) |
| `disks[].asleep` | A hard drive that has spun down. It is not queried, so its other values are the last ones read |
| `disks[].read_bps`, `write_bps`, `busy_pct` | Live read and write speed in bytes per second, and the share of time the drive was busy |
| `disks[].vols[]` | Lettered partitions on the drive: `letter`, `label`, `total_gb`, `free_gb` |
| `net.down_mbps`, `up_mbps` | Total download and upload speed over the physical adapters, megabits per second. `null` on the very first reading |
| `net.up_quiet_s`, `down_quiet_s` | Seconds since total upload (or download) was last above 1 Mbps; `null` until it has been seen above that. Useful to spot an upload that has stalled |
| `net.adapters[]` | Physical network adapters (Ethernet, Wi-Fi, mobile broadband). Virtual ones such as VPNs, Hyper-V switches and WSL are left out because their traffic also passes through a physical adapter |
| `net.adapters[].n`, `name`, `desc`, `kind`, `up` | Windows interface index, adapter name as in Network Connections, device description, `ethernet`, `wifi` or `mobile`, and whether it is connected |
| `net.adapters[].down_mbps`, `up_mbps`, `link_down_mbps`, `link_up_mbps` | Live speed and the negotiated link speed, megabits per second |
| `net.adapters[].recv_gb`, `sent_gb`, `errors` | Data received and sent since the adapter came up, and errors plus dropped packets |
| `net.adapters[].wifi` | Wi-Fi only, while connected: `ssid`, `signal_pct`, `standard` (`Wi-Fi 7`, `Wi-Fi 6`, ...), `rate_down_mbps`, `rate_up_mbps`. Read every 5 seconds |
| `net.adapters[].wifi_hidden` | `"location"` when Windows refuses the Wi-Fi details because Location is off (Windows 11 24H2 and later treat the network name as location data), otherwise `null`. `wifi` is then `null`; the speeds and link rate still work |
| `live.on` | Whether Live model stats is on |
| `sensors.temps[]` | Board temperatures: `id`, `label`, `v` (degrees C or `null`), `probe` (thermistor header), `socket` (CPU socket sensor) |
| `sensors.fans[]` | Board fans: `id`, `label`, `rpm` (or `null`) |
| `procs.cpu[]`, `procs.mem[]` | Top apps by CPU percent (`pct`) and memory (`gb`), with process count `n` |
| `self` | hwcast's own CPU, memory and sampling time (`gpu_procs_ms` is the cost of the last GPU process reading) |
| `notes[]` | Detection notes, for troubleshooting |

Any value can be `null` when the sensor is missing on a given machine. Sensor `id`s are stable across restarts; labels can be renamed by the user, so match on `id` when you need a specific board sensor.

## Minimal example

```powershell
curl.exe -sN http://127.0.0.1:8340/events
```

A mod is that loop plus a parser: read lines, keep the ones starting with `data: `, parse the JSON, act on it. [hwcast-gcb200](https://github.com/ShreyamMaity/hwcast-gcb200) is a complete example in Rust that also installs itself as a low-privilege Windows service.

## Guidelines

- Keep hwcast read only. A mod should not ask users to change hwcast's service account or open it to the internet.
- Run with the least privilege you need. The LocalService account is enough for anything that only talks to the network or a USB serial device.
- Name your project `hwcast-<thing>` and open a pull request to list it in the README's Mods table.
