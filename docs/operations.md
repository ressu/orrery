# Operations

This page covers running Orrery behind a reverse proxy, collecting metrics with Prometheus and
Grafana, and connecting slicers.

## Reverse proxy

By design, Orrery doesn't serve HTTPS or handle `route_prefix` itself; a reverse proxy handles
TLS and path routing. Put a reverse proxy in front of Orrery for HTTPS or to serve multiple
instances under path prefixes, such as with Caddy:

```caddyfile
printer.local {
    handle_path /printer1/* {
        reverse_proxy 127.0.0.1:7125
    }
    handle_path /printer2/* {
        reverse_proxy 127.0.0.1:7126
    }
}
```

`handle_path` strips the prefix and rewrites both HTTP requests and WebSocket upgrades before
forwarding them, so Orrery sees requests at `/`.

If your proxy forwards only specific paths and you use Prometheus, forward `/metrics` as well.

### Client addresses and proxy logins

To read `X-Real-Ip` and `X-Forwarded-For` headers from a proxy, list the proxy's address under
`trusted_proxies` in `[authorization]` (see [Access and
logins](configuration/access.md#proxies)). Keep `[server] use_xheaders = true` enabled.

If the proxy sits on an address that already has a role in `[authorization.networks]`, requests
without forwarded address headers inherit the proxy's role. Keep proxy hosts out of
`[authorization.networks]` and give local tools API keys instead.

When using `[authorization.proxy_login]`, make sure the proxy strips any client-supplied user
header before setting its own.

## Prometheus and Grafana

Orrery exposes Prometheus metrics at `/metrics` when `[metrics] enabled = true` (see
[Metrics](configuration/metrics.md)).

### Scraping `/metrics`

`/metrics` requires the `viewer` role. Create a key for Prometheus in `orrery.toml`:

```toml
[authorization.keys]
viewer = ["prometheus"]
```

Restart Orrery, print the secret with `~/orrery/orrery key show prometheus`, and store it on
your Prometheus host (for example, `/etc/prometheus/orrery.key`). Prometheus 2.55 or later can
send it in a header:

```yaml
scrape_configs:
  - job_name: orrery
    static_configs:
      - targets: ["printer.local:7125"]
    http_headers:
      X-Api-Key:
        files: [/etc/prometheus/orrery.key]
```

A Prometheus host on a network with the `viewer` role needs no key. For host CPU, memory, disk,
and network metrics, run [node_exporter](https://github.com/prometheus/node_exporter) alongside
Orrery.

### Grafana dashboards

Two example dashboards for Grafana 12 are included in the repository:

- [`orrery-overview.json`](configuration/grafana/orrery-overview.json) (**Orrery / Overview**):
  compares Orrery across printers, including CPU, wakeups, memory by process, requests,
  notifications, and metadata/database timings.
- [`orrery-printer.json`](configuration/grafana/orrery-printer.json) (**Orrery / Printer**):
  shows one printer's state, job progress, temperatures, heater power, fans, and Orrery resource
  usage.

Import them from **Dashboards > New > Import** or provision them from files. Both ask for a
Prometheus data source and filter by the `instance` label, and both include a **Host** link to
`node_exporter`'s **Node Exporter / Nodes** dashboard when `node_exporter` shares the same
`instance` label.

## Slicers

### Connecting PrusaSlicer, OrcaSlicer, and Cura

PrusaSlicer, OrcaSlicer, SuperSlicer, and Cura's OctoPrint plugin connect through
`[octoprint_compat]` (see [OctoPrint's API](configuration/octoprint.md)).

1. Add an `operator` key in `orrery.toml`:

   ```toml
   [authorization.keys]
   operator = ["prusaslicer"]
   ```

2. Restart Orrery and print the secret:

   ```bash
   ~/orrery/orrery key show prusaslicer
   ```

3. In the slicer, add a physical printer with host type **OctoPrint**, the printer's address
   (such as `http://printer.local`), and the key's secret.

On a network that already has a role in `[authorization.networks]`, the slicer works without a
key under that network's role.
