# Avahi discovery

Orrery can announce itself on the local network over mDNS (`_moonraker._tcp`) through the host's
`avahi-daemon` over D-Bus, so clients such as Fluidd, Mainsail, Mobileraker, and slicers can
find the printer without its IP address.

To turn it on, add `[avahi]` to `orrery.toml`:

```toml
[avahi]
```

For legacy `[zeroconf]` in `moonraker.conf`, see [Moonraker compatibility](moonraker-compat.md).

## Options

| Option | Default | What it does |
|---|---|---|
| `enabled` | `true` | Turns Avahi publishing on or off when `[avahi]` is present |
| `mdns_hostname` | Host's Avahi name | Hostname used for the mDNS service (`Orrery @ <host>`) |

## Requirements

- **Avahi on D-Bus:** Orrery talks to `org.freedesktop.Avahi` on the system D-Bus. If
  `avahi-daemon` isn't running, Orrery logs a warning in `server.info` and continues without
  mDNS discovery.
- **No SSDP:** Orrery doesn't support UPnP/SSDP.
