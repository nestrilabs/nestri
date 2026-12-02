# Imported code

The client-side streaming crates were imported from `nescore` at commit `98e0d4d` (2026-10-09), under Apache-2.0 by the owner's decision on 2026-12-02. History stays in `nescore`; this tree starts from the import commit.

| Path | What it is |
|---|---|
| `crates/nesclient` | Ticket, iroh transport, datagram reassembly, audio playout, input, session record |
| `crates/nesrecon` | Vulkan decode, reconstruction, present timing |
| `crates/nesmedia` | Codec, colour, cursor and PyroWave types shared by the client |
| `crates/nespaint` | The overlay renderer used by the client |
| `crates/neslan` | LAN discovery and the agent's stream listing |
| `apps/nesvideo` | The reference client binary |

The import kept the dependency revisions that tree used:

- `pixelforge` `936d412e1a73917e0e108c4ab18bf5208b1681ac` (v0.9.1)
- `cros-codecs` `4fdeeb8a9c8c557d4c030253f6788bff25486473` (currently the fork's HEAD)
- `ash` / `ash-window` `f4c2ca3e4f6b998d5254ad101a32f024d87cdec2`

`nesprotocol` and `nespyro` now resolve to this workspace's crates, which are at the same v2 revision (`7670988`) the imported client pinned.

The next step is a separate pixelforge upgrade. It is not a version bump: v0.11 through v0.14 change the decode API and move the Vulkan bindings to `pixelforge-ash`, so `nesrecon` has to be ported deliberately.
