# Enable RDP in a guest

Remote Desktop Protocol (RDP) lets a desktop client show and control a guest's desktop over the network. libvirt on the
host offers no RDP display for a VM, so RDP comes from software inside the guest. Enable it there, then connect a
client on the host to the guest's own address on TCP port 3389. `vm_addresses` reports the address. The VM needs a
network the host reaches, such as libvirt's `default` network. A VNC or SPICE display (`create_vm` and `set_display`)
needs none of this.

The server does not change RDP in a guest. You can run the steps below yourself, or let an agent run them with `exec`.

> [!CAUTION]
> Enabling RDP opens port 3389 in the guest. Any machine that can reach the guest's address can then try to sign in.
> Enable it only on a network you trust, give every account that may sign in a strong password, and turn RDP off when
> you no longer need it.

## Windows

Only the Pro, Enterprise and Education editions and Windows Server host RDP; Home does not
([Microsoft Learn][ms-rdp]). The guest agent runs as `SYSTEM`, so `exec` can make these changes. Run each command in
PowerShell, the default shell:

1. Require Network Level Authentication (NLA), which makes a client sign in before the session starts. A value of 0
   allows clients without NLA. Run this before you open the port:

   ```powershell
   Set-ItemProperty -Path 'HKLM:\System\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp' -Name UserAuthentication -Value 1
   ```

2. Allow RDP connections by setting the registry value `fDenyTSConnections` to 0:

   ```powershell
   Set-ItemProperty -Path 'HKLM:\System\CurrentControlSet\Control\Terminal Server' -Name fDenyTSConnections -Value 0
   ```

3. Open port 3389 by enabling the firewall rule group:

   ```powershell
   Enable-NetFirewallRule -DisplayGroup 'Remote Desktop'
   ```

4. Start `TermService`, the service that listens on the port:

   ```powershell
   Start-Service TermService
   ```

Administrators and members of the `Remote Desktop Users` group can sign in, and the account needs a password. To check
that the guest listens, run `Get-NetTCPConnection -LocalPort 3389 -State Listen` in the guest. Then connect a client on
the host to the guest's address.

To turn RDP off again, set `fDenyTSConnections` back to 1, then run
`Disable-NetFirewallRule -DisplayGroup 'Remote Desktop'` and `Stop-Service TermService -Force`.

## GNOME

GNOME Remote Desktop shares the session of a logged-in user over RDP. It needs a TLS key and certificate, and RDP
credentials of its own. Run these commands as the desktop user in the guest, in a graphical session. They follow the
[GNOME Remote Desktop 51.1 configuration guide][grd-guide].

```sh
dir=~/.local/share/gnome-remote-desktop
mkdir -p "$dir"
openssl req -new -newkey rsa:4096 -days 720 -nodes -x509 -subj /CN=gnome-guest -out "$dir/tls.crt" -keyout "$dir/tls.key"
grdctl rdp set-tls-cert "$dir/tls.crt"
grdctl rdp set-tls-key "$dir/tls.key"
grdctl rdp set-credentials          # reads the username and password from standard input
grdctl rdp disable-view-only        # allows keyboard and mouse input
grdctl rdp enable
systemctl --user enable --now gnome-remote-desktop.service
```

`grdctl status` shows the result. Locking the screen closes this kind of connection. The guest agent runs as root, so
`exec` can run these commands only as the desktop user, with that user's `XDG_RUNTIME_DIR` and session bus; a terminal
in the session is simpler. GNOME Remote Desktop also has a headless mode and a system service mode for guests that
nobody is logged in to, described in the same guide.

To turn RDP off again, run `grdctl rdp disable`.

[grd-guide]: https://gitlab.gnome.org/GNOME/gnome-remote-desktop/-/blob/51.1/docs/configuration.md
[ms-rdp]: https://learn.microsoft.com/en-us/windows-server/remote/remote-desktop-services/remotepc/remote-desktop-allow-access
