# Access and logins

Orrery decides what each client may do based on its role. A client gets a role from its network,
an API key, or a user login, and the highest role wins.

For Moonraker's `moonraker.conf` options (`trusted_clients`, `enable_api_key`) and
`[moonraker_compat]`, see [Moonraker compatibility](moonraker-compat.md).

## Roles

| Role | What it may do |
|---|---|
| `viewer` | Watch the printer: status, files, print history, the job queue, and webcams |
| `operator` | Run the printer: G-code, printing, the job queue, file changes, Spoolman, logs, and frontend settings |
| `admin` | Everything: changing config, restarting services, rebooting, shutting down, keys, and backups |

The unix socket (`~/printer_data/comms/moonraker.sock`) gives `admin` to Orrery's own user and
`root`.

## `[authorization]` options

| Option | Default | What it does |
|---|---|---|
| `default_role` | none | Role for a user who logs in without an entry in `[authorization.users]`. Without it, their login is refused |
| `force_logins` | `false` | With `true`, networks give no role, so every browser must log in. Keys and the unix socket still work |
| `login_timeout` | `90` | Days before a user must log in again |
| `max_login_attempts` | none | Failed logins from one address before Orrery locks out that address |
| `login_lockout` | `15` | Minutes Orrery refuses logins after `max_login_attempts` failures |
| `local_logins` | `true` | With `false`, users can't log in with a password (for example, when a proxy logs them in) |
| `trusted_proxies` | none | IP addresses or networks of reverse proxies whose forwarded address headers Orrery trusts |
| `cors_domains` | none | Origins (websites) whose browser pages may talk to Orrery |

Unlike Moonraker, Orrery's login lockout ends after `login_lockout` minutes, and restarting
Orrery clears it.

## Trusted networks

A network's role sets what devices on that network may do without a key or a login. List
networks for each role in `[authorization.networks]`:

```toml
[authorization.networks]
admin = ["192.168.1.10", "10.8.0.0/24"]
operator = "192.168.1.0/24"
viewer = "192.168.1.134"
```

- Each role takes one IP address or CIDR network in quotes, or a list of them.
- The most specific match wins. Above, `192.168.1.134` gets `viewer` even though it falls inside
  the `operator` network.
- A device on no listed network gets no permissions without a key or a login.
- Orrery doesn't resolve host names yet, so list IP addresses or CIDR ranges.

## API keys

An API key gives a role to a program that can't log in, such as Home Assistant or Mobileraker.
List keys by role in `[authorization.keys]`:

```toml
[authorization.keys]
operator = ["homeassistant", "mobileraker"]
viewer = "dashboard"
```

A key name may use letters, digits, `_`, and `-`. Use `~/orrery/orrery key` to create, list,
show, rotate, move, or delete keys; see [Managing API keys](../cli.md#managing-api-keys).

You can also edit `[authorization.keys]` by hand. Orrery generates a secret for each new key on
startup and deletes secrets for removed keys. After editing `orrery.toml` by hand, restart
Orrery before using `orrery key create`, `role`, or `delete`.

To block `orrery key` from editing `orrery.toml`, set `config_edits = false` in `[server]`.
Secrets live in Orrery's database (`orrery.redb`), not in `orrery.toml`.

## Users and logins

Users log in from Fluidd's or Mainsail's login page. Assign roles to users in
`[authorization.users]`:

```toml
[authorization]
default_role = "viewer"

[authorization.users]
admin = "alex"
operator = ["sam", "guest"]
```

- A user who logs in without an entry in `[authorization.users]` gets `default_role`, or is
  refused if `default_role` isn't set.
- Without `[authorization.users]`, every local user gets `admin`, and Orrery logs a warning on
  startup.
- A login can raise a role and never lowers one. A user logging in from an `admin` network stays
  `admin`.
- A user can't share a name with an API key.

An admin can add and delete users in Fluidd's settings, and users can change their own passwords
there. You can also manage users from the shell with `~/orrery/orrery user`; see [Managing
users](../cli.md#managing-users).

## Proxies

List reverse proxy addresses in `trusted_proxies` under `[authorization]` so Orrery reads
`X-Real-Ip` and `X-Forwarded-For` only from proxies you trust:

```toml
[authorization]
trusted_proxies = ["127.0.0.1"]
```

Without `trusted_proxies`, Orrery trusts no proxy. `[server] use_xheaders = false` disables
proxy headers completely.

If a trusted proxy's own address has a role in `[authorization.networks]`, a request through
that proxy without a client address header gets the proxy's role, and Orrery warns on startup.
Leave proxy hosts out of `[authorization.networks]` and give local programs API keys instead.
See [Reverse proxy](../operations.md#reverse-proxy) for setup examples.

### Logins through a proxy

A proxy such as `oauth2-proxy` or Caddy's `forward_auth` can authenticate users and pass the
username in a header:

```toml
[authorization]
trusted_proxies = ["127.0.0.1"]

[authorization.proxy_login]
header = "X-Forwarded-User"
```

- `header` defaults to `X-Forwarded-User`.
- `trusted_proxies` is required when `[authorization.proxy_login]` is set.
- The proxy must strip any client-supplied header of the same name.
- The user's role comes from `[authorization.users]` or `default_role`.
- Users log out at the proxy, not in Orrery.

## Browsers on other sites

List websites allowed to make cross-origin requests to Orrery in `cors_domains` under
`[authorization]`:

```toml
[authorization]
cors_domains = ["https://my.fluidd.example", "http://*.local"]
```

Pages served from an address in `[authorization.networks]` are allowed without listing them
here.
