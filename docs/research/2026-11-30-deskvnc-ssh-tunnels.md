# DeskVNC: SSH tunnels, host keys, credentials and agent limits

Subject: how DeskVNC reaches remote machines over SSH, as input for a remote-libvirt and remote-display design.
DeskVNC commit `a7176e65e0c6393eb01943b332151576e7753643`. Date: 2026-11-30. Read from a local clone; nothing was run.

Paths are relative to the clone root. "Read" means the cited lines say it. "Inferred" means I concluded it from what I
read and did not see it stated.

## 1. SSH implementation

- It uses the `russh` library in-process and never calls the system `ssh` binary. The only `ssh-keygen`, `ssh-agent`
  and `ssh-add` calls are in tests (`crates/ssh-transport/tests/ppk.rs:625`, `patches/russh-0.65.1/src/tests.rs:1463`).
  Read.
- `russh = "0.65"` (`Cargo.toml:127`) resolves to a vendored copy, `patches/russh-0.65.1` (`Cargo.toml:213`,
  `Cargo.lock:8180`). The copy carries one upstream pull request so that `rsa` 0.10 and `ssh-key` 0.7.0-rc.12 can
  coexist (`patches/README.md:26-39`). `russh-sftp` is 3.0.1 (`Cargo.lock:8261`).
- Authentication has four kinds: password (`crates/ssh-transport/src/connect.rs:301`), key file (`:306`), key text from
  memory (`:323`, used by the phone app) and ssh-agent (`:337`). There is no keyboard-interactive path (no match in
  `crates/`, `src-tauri/src`, `mobile/src-tauri/src`).
- Key formats: OpenSSH and PEM/PKCS#8 through russh, plus PuTTY `.ppk` v2 and v3 (`connect.rs:369-381`,
  `crates/ssh-transport/src/ppk.rs:18`). RSA tries SHA-512, then SHA-256, then `ssh-rsa` (`connect.rs:430-433`).
  Ed25519 and ECDSA load from `.ppk` (`ppk.rs:552,594`). DSA is refused because russh is built without its `dsa`
  feature (`ppk.rs:583-592`, `patches/russh-0.65.1/Cargo.toml:39-45`).
- ssh-agent: `SSH_AUTH_SOCK` on Unix (`connect.rs:490-500`), the OpenSSH named pipe then Pageant on Windows
  (`:504-525`). It tries every identity the agent holds in turn (`:467-486`). It does not read `~/.ssh/config`.
  Inferred from the absence of any such code.

## 2. Host keys

- Trust on first use, with its own store. It never reads `~/.ssh/known_hosts`; the only mention is a filename excluded
  when listing keys (`src-tauri/src/commands/ssh.rs:480-489`).
- The russh handler fingerprints the server key (SHA-256) and asks a `HostKeyVerifier` (`connect.rs:125-151`). Even when
  the server presents a host certificate, only its public key is checked (`:132-136`); a CA is not consulted. Inferred.
- Three outcomes (`crates/ssh-transport/src/hostkey.rs:52-66,121-140`): trusted when the fingerprint matches, unknown
  when there is no pin, changed when the pin differs. The pin compares the fingerprint only, and stores one key per
  host and port. A server that offers a different key type could therefore read as changed. Inferred.
- Unknown: the connect fails with `HostKeyUnknown`, the UI shows the fingerprint, and a retry carrying the accepted
  fingerprint pins it (`src-tauri/src/tunnel.rs:128-151`). Changed: a hard stop with no override (`:152-166`,
  `connect.rs:269-276`). The phone app does the same (`mobile/src-tauri/src/tunnel.rs:234-275`).
- The pin key is the canonical host (lowercased, brackets and trailing dot removed) plus the port
  (`crates/ssh-transport/src/config.rs:65-69`, `hostkey.rs:16-22`).
- The store is `ssh_host_keys.json` in the app data directory, written with a plain `fs::write` and not atomically
  (`src-tauri/src/commands/files.rs:42,98-112`). A pin file that fails to parse becomes an empty store without a
  warning (`:69-72`), so every host would read as unknown again. The phone writes through a temp file and rename
  (`mobile/src-tauri/src/tunnel.rs:222-227`).
- One store serves the tunnel, the SFTP sidecar and the terminal (`files.rs:114-119`).

## 3. Tunnels

- There is no local port and no `ssh -L`. DeskVNC opens a `direct-tcpip` channel and hands the channel to the VNC or
  RDP session as its byte stream (`crates/ssh-transport/src/tunnel.rs:1-9,141-151`). No local process can race for a
  forwarded port. The SSH server dials the target, so `localhost` means the gateway's loopback (`:85-90`).
- It never uses a Unix-socket forward. russh has a `streamlocal` API (`patches/russh-0.65.1/src/client/mod.rs`), but
  nothing in DeskVNC calls it. Read.
- The gateway defaults to the profile's own address (`src-tauri/src/tunnel.rs:113-117`), and the session dials the
  profile's host and port through it. For a loopback-only display the profile address would have to be `localhost` with
  the gateway set explicitly. Inferred from `tunnel.rs:85-90` and `session.rs:1508-1519`.
- One `SshTunnel` is one SSH connection per session, built in `connect_session` (`src-tauri/src/commands/session.rs:1508-1527`).
  I found no pool. Concurrent channel opens on one tunnel queue behind a tokio mutex (`ssh-transport/src/tunnel.rs:43-45,92`).
- Keepalive: a probe every 30 seconds, three misses allowed, so a dead link is called in about 90 seconds
  (`connect.rs:78-84`; the tunnel uses this profile, `tunnel.rs:65`). `TCP_NODELAY` is on (`connect.rs:247`). Connect
  timeout is clamped to 1-120 seconds (`config.rs:181`).
- Reconnect: when the channel fails, `open_stream` drops the carrier, redials, re-verifies the pin and opens the
  channel again (`ssh-transport/src/tunnel.rs:91-116`). The supervisor above it retries with backoff of 250 ms doubling
  to 15 s, plus or minus 20% jitter, with no attempt limit (`crates/remote-core/src/options.rs:732-756`). A session that
  never connected gets one retry (`crates/remote-core/src/reconnect.rs:61`).
- Teardown: `SshTunnel::close` exists (`tunnel.rs:119-125`), but I found no caller. Inferred: dropping the russh handle
  ends the connection (`patches/russh-0.65.1/src/client/mod.rs:324`).
- For VNC the tunnel switches on `allow_insecure`, so a loopback server with security type None works. RDP keeps TLS and
  NLA, because SSH proves the gateway and not the machine behind it (`session.rs:1528-1541`).

## 4. Credentials

- Desktop: the OS keychain through `keyring` 4.2.0 (`Cargo.lock:4917`; Secret Service on Linux,
  `crates/vnc-store/Cargo.toml:46`). The service is `com.deskvncviewer.app`, the account is the host profile id, and the
  value is a JSON blob under 2,560 bytes (`crates/vnc-store/src/creds.rs:18-24,566-568`).
- Fallback when the keychain is unusable: `credentials.enc`, XChaCha20-Poly1305 under an Argon2id key (64 MiB, 3
  passes, 4 lanes), with the header as authenticated data, mode 0600, temp file, fsync and rename
  (`creds.rs:28-38,396-422`). Header cost parameters are capped so a tampered file cannot hang unlock (`:39-45,476-480`).
  Saves made while locked wait in memory until unlock (`:207-218`). Secrets are zeroized.
- The webview never gets a secret back: no `get_password` command exists (`src-tauri/src/commands/credentials.rs:3-9`),
  and `SshAuth` implements `Deserialize` but not `Serialize`, with a redacting `Debug` (`ssh-transport/src/config.rs:3-6,117-135`).
- Quirk, read: for `Stored` auth the stored `ssh_passphrase` slot is sent as the SSH password
  (`files.rs:1223-1224,1245`).
- Phone: iOS Keychain, Android Keystore, memory-only elsewhere (`mobile/src-tauri/src/vault.rs:1-12`). The tunnel secret
  is its own entry, `<host id>.ssh` (`:61-66`). A pasted key is capped at 32 KiB (`mobile/src-tauri/src/tunnel.rs:86`).

## 5. Discovery

- `vnc-discovery` scans the local network from the client: mDNS `_rfb._tcp` plus two auxiliary types
  (`crates/vnc-discovery/src/mdns.rs:13-15`), and a rate-limited subnet sweep (ports 5900-5906, 500 per second, 200 in
  flight) that reads the 12-byte RFB banner and sends nothing (`src/types.rs:355-374`, `src/lib.rs:1-27`). It also probes
  RDP on 3389 and a Boundary port. It refuses large subnets and skips loopback by default (`lib.rs:209-238,388-399`).
- It never asks libvirt. The only libvirt or QEMU text is a label guess on banner strings
  (`src-tauri/src/commands/discovery.rs:98`). It has no SSH dependency (`crates/vnc-discovery/Cargo.toml:11-42`), so it
  cannot see a display bound to a remote machine's loopback.

## 6. Agent access

- The agent surface is a local Unix socket, mode 0600 (`src-tauri/src/agent/mod.rs:1271-1274`), and an MCP adapter,
  `dvv mcp`. The HTTP form binds 127.0.0.1 with a bearer token (`docs/AGENTS.md:243-252`).
- I found no verb that creates a tunnel, enters a host, key or password, or edits the library; the granted
  capabilities include `HostsRead` and no write (`server.rs:330`). `limb.open` takes a host id or address, a port, a
  protocol and a slot (`src-tauri/src/agent/server.rs:1932-1943`). Fields such as `password`, `user`, `keyPath` and
  `privateKey` are refused by name (`agent/wire.rs:200-231`, called at `server.rs:2016`).
- Host allowlist: the target must be a saved machine or one already open (`server.rs:2141-2220`). A saved host id fixes
  the saved port and protocol (`:2176-2187`). An address form lets the agent pick protocol and port on a known address
  (`:2197-2212`), so the limit is per host and not per port.
- The tunnel comes from the saved profile through the same path as a person's click (`commands/agent.rs:150-165`,
  `session.rs:1351-1357`). Inferred: an agent cannot change it. Not read: which profile an address-only open matches.
- Host keys: an agent cannot accept an unknown key, and nobody can pass a changed one (`server.rs:57-61`).
- Capabilities gate each verb (`server.rs:324-338`). `exec` is never part of a role bundle
  (`crates/limb-core/src/capability.rs:147`). Files and exec ride a second SSH connection opened on first use
  (`server.rs:46-61,310-319`).

## 7. Reuse for virtmanager-mcp

Licence facts, read:

- Every DeskVNC crate says `license.workspace = true` (for example `crates/ssh-transport/Cargo.toml:6`), and the
  workspace says `MIT OR Apache-2.0` (`Cargo.toml:71`). Only the root holds `LICENSE-MIT` (copyright 2026 Godwin Sam
  Josh) and `LICENSE-APACHE`. No crate directory has its own licence file.
- The vendored russh declares `license = "Apache-2.0"` only (`patches/russh-0.65.1/Cargo.toml:29`) and has no LICENSE
  file in the folder.

Conclusions:

- **As a dependency: no.** `ssh-transport`, `ssh-core` and `vnc-files` link russh. Apache-2.0 alone cannot be combined
  with GPL-2.0-only, so any build with those crates fails the project's licence rule. DeskVNC's own code could be taken
  under its MIT option, but that does not remove russh. `vnc-store` has no russh link, but pulls in `rusqlite`
  (bundled), `keyring`, `argon2` and `chacha20poly1305`; their licences are not in the clone, so I did not check them.
  A Tauri-bound crate such as `vnc-store` is also a poor fit for a headless server. Inferred.
- **As an idea:**
  - A `direct-tcpip` channel handed straight to the viewer, with no local listening port.
  - A host-key store that is separate from the OS, keyed by canonical host and port, with a hard stop on change.
  - Unknown-key prompts that name the fingerprint and need a person.
  - Credentials the agent never carries, rejected by field name.
  - A saved-hosts allowlist, tightened to host and port.
- **As copied code:** `hostkey.rs` and `config.rs` have no russh calls and could be copied under the MIT option with the
  notice kept. Inferred from reading both files; I did not check what else they import.
- **Not at all:**
  - The `~/.ssh` key discovery and `.ppk` loader: libvirt's `qemu+ssh://` runs the system `ssh`, which already honours
    `known_hosts` and the agent. Inferred.
  - Subnet scanning, because it cannot see loopback-bound displays.
  - `allow_insecure` for tunnelled VNC, unless the grant model says the tunnel proves the machine.

## Open questions

- Which profile an address-only `limb.open` resolves to, and so which tunnel it uses (`commands/agent.rs` past line 219).
- Whether the TOFU pin misreads a server that offers several host key types (`hostkey.rs:133`, russh key-type order).
- The licences of the third-party crates other than russh; `Cargo.lock` does not record them.
