//! `.local` mDNS hostname resolution via Avahi over D-Bus (for static musl binaries without
//! `nss-mdns`).

use std::net::IpAddr;

use orrery_dbus::{Bus, Call, Value};

use crate::config::{ControllerEndpoint, format_http_base_url};

const AVAHI_DEST: &str = "org.freedesktop.Avahi";
const AVAHI_SERVER_PATH: &str = "/";
const AVAHI_SERVER_IFACE: &str = "org.freedesktop.Avahi.Server";
const AVAHI_IF_UNSPEC: i32 = -1;
const AVAHI_PROTO_INET: i32 = 0;
const AVAHI_PROTO_UNSPEC: i32 = -1;

/// Resolves a `ControllerEndpoint` into an `http://...` base URL, using Avahi D-Bus for `.local`
/// hostnames (with system-resolver fallback) and the system resolver for regular DNS hostnames.
pub async fn resolve_base_url(endpoint: &ControllerEndpoint) -> Result<String, String> {
    match endpoint {
        ControllerEndpoint::Ip(addr) => Ok(format_http_base_url(addr.ip(), addr.port())),
        ControllerEndpoint::Hostname { host, port } => {
            let ip = resolve_hostname(host, *port).await?;
            Ok(format_http_base_url(ip, *port))
        }
    }
}

/// Resolves a hostname to an IP address. `.local` hostnames try Avahi D-Bus first (needed for
/// static musl builds on systems with `libnss-mdns`) and fall back to the system resolver.
pub async fn resolve_hostname(host: &str, port: u16) -> Result<IpAddr, String> {
    let trimmed = host.trim_end_matches('.');
    if trimmed.to_ascii_lowercase().ends_with(".local") {
        match resolve_via_avahi(trimmed).await {
            Ok(ip) => return Ok(ip),
            Err(avahi_err) => {
                if let Ok(ip) = resolve_via_system(trimmed, port).await {
                    return Ok(ip);
                }
                return Err(avahi_err);
            }
        }
    }
    resolve_via_system(trimmed, port).await
}

async fn resolve_via_system(host: &str, port: u16) -> Result<IpAddr, String> {
    let mut addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("can't resolve {host:?}: {e}"))?
        .map(|s| s.ip())
        .collect::<Vec<_>>();
    // Prefer IPv4 when both v4 and v6 are returned.
    addrs.sort_by_key(|ip| u8::from(ip.is_ipv6()));
    addrs.into_iter().next().ok_or_else(|| format!("no IP addresses found for {host:?}"))
}

async fn resolve_via_avahi(host: &str) -> Result<IpAddr, String> {
    let bus = Bus::system().await.map_err(|e| format!("can't connect to system D-Bus to resolve {host:?}: {e}"))?;

    // Prefer IPv4 for embedded LED controllers (ESP8266/ESP32); fall back to any protocol.
    match resolve_on_bus(&bus, host, AVAHI_PROTO_INET).await {
        Ok(ip) => Ok(ip),
        Err(first_err) => resolve_on_bus(&bus, host, AVAHI_PROTO_UNSPEC).await.map_err(|_| first_err),
    }
}

async fn resolve_on_bus(bus: &Bus, host: &str, aprotocol: i32) -> Result<IpAddr, String> {
    let reply = bus
        .call(Call {
            destination: AVAHI_DEST,
            path: AVAHI_SERVER_PATH,
            interface: AVAHI_SERVER_IFACE,
            member: "ResolveHostName",
            args: vec![
                Value::I32(AVAHI_IF_UNSPEC),
                Value::I32(AVAHI_PROTO_UNSPEC),
                Value::str(host.trim_end_matches('.')),
                Value::I32(aprotocol),
                Value::U32(0),
            ],
        })
        .await
        .map_err(|e| format!("Avahi failed to resolve {host:?}: {e}"))?;

    let addr_str = reply
        .get(4)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Avahi returned unexpected ResolveHostName reply for {host:?}"))?;
    addr_str.parse::<IpAddr>().map_err(|e| format!("Avahi returned invalid IP {addr_str:?} for {host:?}: {e}"))
}
