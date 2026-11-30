# DeskVNC: display, input, RDP and the agent surface

Subject: how DeskVNC implements remote display and input over VNC and RDP, as input for direct VNC or RDP use in virtmanager-mcp.
DeskVNC commit `a7176e65e0c6393eb01943b332151576e7753643`. Date: 2026-11-30. Read from a local clone; nothing was run.

Paths are relative to the clone root. "Read" means the cited lines say it. "Inferred" means I concluded it and did not see it stated.

## Findings that matter most

- Both protocol stacks are DeskVNC's own code, with no VNC or RDP crate underneath. VNC covers what a loopback QEMU server needs, including the QEMU extended key event. RDP is Windows-oriented and refuses Standard RDP Security.
- Its typing rule is a design constraint. Typed text goes out as keysyms and never as scancodes. Modifier keys are sent with scancodes, which QEMU's extension turns into key positions.
- The agent layer cannot be lifted whole. `dvv` (the MCP server) only works through the running GUI app. The reusable parts are `agent-lease`, `agent-perception` and the ideas in them.

## 1. VNC: protocol, encodings, frames

- Own code, not a crate. `README.md:221-222` says so, and `Cargo.lock` holds no VNC or RDP crate beyond the workspace's own (`vnc-*` at `:10833-10958`, `rdp-*` at `:7819-7884`). Read.
- Third-party pieces: `flate2` 1.1.11 on `zlib-rs` 0.6.8 (`Cargo.toml:95`, `Cargo.lock:3140,12731`), `zune-jpeg` 0.5.15 (`:12762`), `rustls` 0.23.46 (`:8340`), `rsa` 0.10.0 (`:8135`).
- RFB 3.3, 3.7 and 3.8 (`crates/vnc-core/src/proto/version.rs:35-37`). Minors 4 to 6 count as 3.3, above 3.8 as 3.8 (`:88-94`).
- Security types (`crates/vnc-core/src/types.rs:87-103`): None, VncAuth, Tight, VeNCrypt, RA2, three Apple types and MS-Logon II. VeNCrypt has plain, anonymous-TLS and X.509 subtypes (`security/vencrypt.rs:49-64`). SASL is not implemented (`:77-78`). The client picks the strongest type offered (`security/mod.rs:310`).
- Advertised encodings, in order (`quality/mod.rs:530-571`): Tight, H.264 when allowed, ZRLE, CopyRect, Hextile, Zlib, Raw. Pseudo-encodings follow: cursors, desktop size, fence, continuous updates, extended mouse buttons, QEMU extended key event, QEMU LED state, extended clipboard, JPEG quality and compression levels. An RRE decoder exists but is not advertised, and neither is the QEMU pointer-motion constant (`types.rs:55`).
- Tight handles fill, JPEG and basic compression (`encodings/tight.rs:1-14`). Decoded output is RGBA (`crates/remote-core/src/events.rs:27-29`).
- Frame flow: SetPixelFormat, SetEncodings, then one full non-incremental request (`session/connection.rs:1062-1079`). After that, one incremental request stays outstanding, and the next goes out when an update starts arriving (`session/run_loop.rs:1177-1198`). If the server announces Continuous Updates, the client enables them instead (`:1033,1610-1612`).
- Change detection is the server's rect list: `SessionEvent::FramebufferUpdate { rects, damage }` (`events.rs:92-98`). `SetAlwaysRefresh` re-fetches the whole screen instead (`commands.rs:40-43`).
- The session keeps no framebuffer (`crates/agent-perception/src/lib.rs:9-19`). The agent crate keeps its own RGBA mirror and compares old and new bytes per 64-pixel cell, so resent unchanged regions do not count as change (`mirror.rs:134,183-208,368-375`).
- Only a mock server tests the QEMU extensions (`crates/vnc-core/tests/common/mock_server.rs:232,525`). `README.md:226` claims QEMU interoperability; I found no live QEMU test or CI job.

## 2. Input

- Messages (`crates/vnc-core/src/input/mod.rs`): KeyEvent (`:34-37`), PointerEvent with absolute u16 coordinates (`:45-49`), extended buttons only after the `-316` extension (`:54-60`), and the QEMU extended key event carrying keysym plus XT set-1 scancode (`:65-72`).
- Routing (`session/run_loop.rs:2406-2429`): a QEMU event goes out only if the server announced the extension, `prefer_scancodes` is on (default true, `session/connection.rs:58`) and the command carries a scancode. Otherwise a plain KeyEvent goes out. The code comment says QEMU applies its own keymap to the scancode and ignores the keysym.
- Scancodes come from a DOM `KeyboardEvent.code` table; E0 keys have bit 7 set (`input/scancode.rs:4-11`). The keysym table assumes a US layout (`input/keysym.rs:4-5`). A "match my local layout" switch sends keysyms only (`CHANGELOG.md:3448-3455`).
- Typing text, the agent path: one keysym down/up pair per code point with `keycode: None` (`crates/agent-plane/src/lowering.rs:375-413`). Latin-1 is its own keysym, above that `0x01000000 + codepoint` (`crates/limb-core/src/keys.rs:67-80`). The reason: a scancode would type `q` for `a` on an AZERTY remote with no error (`keys.rs:3-25`). Modifiers held for a click do use scancodes (`lowering.rs:546-555`); I did not read the `dvv_key` lowering. A wpm throttle paces typing (`mcp/manifest.rs:222`).
- Lease changes release held buttons first, then keys (`run_loop.rs:2431-2451`).
- RDP reuses the XT table and sends Unicode events for keysyms with no scancode (`crates/rdp-core/src/session/input.rs:1-16,183-185,231-248`).
- Inferred: how QEMU's VNC server maps an arbitrary Unicode keysym depends on its keymap. DeskVNC does not test that.

## 3. RDP

- Four crates, all DeskVNC's own: `rdp-pdu` parses PDUs, `rdp-codecs` decodes bitmaps, `rdp-auth` runs CredSSP and NTLMv2, and `rdp-core` owns sockets, the connection sequence and channels (`crates/rdp-core/src/lib.rs:1-10`). They are written from Microsoft's specifications (`docs/RDP_SPEC_NOTES.md:3-4`). There is no IronRDP or FreeRDP dependency.
- Security: the request offers TLS and CredSSP and adds RDSTLS only after a server redirect (`connection/negotiate.rs:78-105`). A server that selects Standard RDP Security is refused (`:24-28,86-91`). Auth is NTLMv2 (`:69-72`); Kerberos sits behind the `kerberos` feature (`crates/rdp-auth/src/lib.rs:16-21`). TLS 1.0 and 1.1 need an optional vendored OpenSSL, off by default (`crates/vnc-transport/Cargo.toml:48-61`).
- Graphics: interleaved RLE, planar, RemoteFX, ClearCodec, NSCodec, progressive and ZGFX are decoded in DeskVNC's code (`crates/rdp-codecs/src/lib.rs:3-6,21-29`). H.264 (AVC420) is only parsed; the video goes undecoded to the webview (`:35-41`, `crates/rdp-core/src/channels/egfx/mod.rs:762-770`). Capability sets 8 and 8.1 are advertised (`:84`), with the AVC420 flag only when enabled (`:188-206`).
- The graphics pipeline is off by default, so sessions use legacy bitmap updates (`crates/remote-core/src/options.rs:407-418,458`). The H.264 option is `graphics_pipeline && codecs.avc420` (`crates/rdp-core/src/options.rs:141-143,336`). Inferred: a headless client turns it off to get decodable pixels.
- Spec risk: the ZGFX literal token rows are reconstructed, not checked against a vector (`RDP_SPEC_NOTES.md:18-49`).
- What works, by the repository's own records: a real Windows 11 capture fixed a fast-path bug (`RDP_SPEC_NOTES.md:84-99`); xrdp 0.10.6.1 with H.264 was benchmarked (`docs/benchmarks/latest-fast-cut.md:86-87`); GNOME Remote Login works after sign-in via an RDSTLS redirect (`CHANGELOG.md:407-414`); `gnome-remote-desktop` requires the graphics pipeline (`crates/rdp-core/examples/rdp_probe.rs:103-108`). I found no record of GNOME's per-user screen sharing or of a QEMU-hosted Windows guest.

## 4. Agent surface

- `dvv` is a hand-written JSON-RPC MCP server with no SDK (`crates/dvv/Cargo.toml:15-17`), with stdio and an optional loopback HTTP transport (`docs/AGENTS.md:37-47`). It needs the GUI app running: sessions and credentials live there, and `dvv` reaches them over a local socket (`crates/dvv/src/plane.rs:1-24`).
- It declares 26 tools (`mcp/manifest.rs:40`, `:130-414`; the comment at `:3` still says twenty four): hosts, open, close, status, control, click, type, key, screen, wait, plan, clipboard, run, terminal, files, groups, signals.
- Screen description: `dvv_screen` returns an image block plus `imageSpace`, which maps picture points back to framebuffer pixels (`manifest.rs:240-255`). Forms are full, region and damage-crop; defaults are long edge 1456 and JPEG quality 80 (`encode.rs:43-51`). The default read is a crop around what changed (`ladder.rs:7-19`).
- A read of a region the mirror cannot vouch for is refused or annotated (`agent-perception/src/lib.rs:45-51`); undecoded H.264 rects mark their region stale (`mirror.rs:443-460`).
- There is no OCR and no widget tree (`lib.rs:76-85`). `dvv_wait` serves screen-stable, screen-changed and idle; text waits are not served (`manifest.rs:257-268`). `dvv_plan` needs a sensor on the guest that reads Windows UI Automation (`:271-279`).
- Fences: a geometry generation on every coordinate (`manifest.rs:117-123`), and a content fence that refuses typing after a large repaint until the agent reads the screen (`docs/AGENTS.md:315-336`), measured in changed 64-pixel cells (`mirror.rs:360-367`).
- Lease (`crates/agent-lease`): depends only on `serde` and `thiserror` and keeps no clock (`Cargo.toml:16-18`, `src/lib.rs:23-29`). Priorities: Admin 900, Owner 200, Human 100, Agent 50 (`party.rs:42-49`). Exclusive mode only (`policy.rs:20-28`). Defaults (`:119-133`): lease TTL 60 s, agent idle revoke 30 s, person idle 20 s before agents regain control, contended idle 8 s.
- A person's input takes the wheel at once (`policy.rs:54-62`). Every lease change returns a release obligation as data (`lib.rs:31-47`). The viewer's board keeps one lease per session and measures use by input that passes through it (`board.rs:1-21`). Inferred: a person using a separate VNC client against the same VM would be invisible to such a lease.

## 5. What virtmanager-mcp could take

Licence, read: every crate has `license.workspace = true`, and the workspace says `MIT OR Apache-2.0` (`Cargo.toml:71`). `LICENSE-MIT` and `LICENSE-APACHE` sit at the root only. Taking the MIT option lets the code join a GPL-2.0-only work, with the MIT notice kept; Apache-2.0 alone would not. Not read: licences of third-party crates and of the vendored `patches/`. Check them before adopting anything. Inferred, not read here: OpenSSL 3.x is Apache-2.0, so the `legacy-tls` feature (`vnc-transport/Cargo.toml:61`) must stay off.

As a dependency (MIT):
- `vnc-core` with `remote-core`, `remote-pixel` and `vnc-transport`. A `StreamConnector` can supply a custom byte stream such as a unix socket (`crates/vnc-transport/src/lib.rs:33-64`). Costs: it pulls `rdp-pdu`, `rustls` and the Apple and RA2 crypto; the workspace needs Rust 1.95 (`Cargo.toml:70`) and this project is on 1.94; the crates are pre-1.0 and by one maintainer (`docs/ARCHITECTURE.md:24-27`, `README.md:264-265`). I did not check whether they are on crates.io.
- `rdp-core` and its set, for Windows guests, with the same costs plus the graphics and H.264 caveats above.
- `agent-lease`: the cheapest to take. It fits only if our server can see that a person uses the VM, which is open.

As an idea:
- The mirror rules: apply rects in order, mark undecodable regions stale, refuse rather than degrade, use rect lists and not their union, and count changed 64-pixel cells.
- Typing as keysyms and modifiers as scancodes, releasing buttons before keys on a handover.
- The two fences, and tool descriptions that say what is not implemented.

Not at all:
- `dvv`, `agent-plane` and `src-tauri`: tied to the GUI app, a session registry and a webview.
- `boundary-*`, `fastlane-sense` and `fastlane-plan`: a helper program and Windows UI Automation on the guest.
- Apple, RA2 and MS-Logon authentication.
- The lease numbers as such: `agent-lease/src/lib.rs:6-12` says they are copied from another project, BrowserGlass, whose licence I could not check.

## Open questions

- Does DeskVNC work against a live QEMU VNC server? Only a mock covers it.
- What does QEMU do with Unicode keysyms and with the QEMU extended key event on a non-US guest layout?
- Are the `vnc-core` and `rdp-core` APIs stable enough to depend on, and are they on crates.io?
- Licences of third-party crates and of `patches/`.
