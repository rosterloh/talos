# Agent Config

The agent reads TOML configuration from `talos-agent.toml` or the path passed to
`--config`.

## Minimal UDS Config

```toml
[transport.uds]
socket_path = "/tmp/talos.sock"
```

## QUIC Config

QUIC requires building with the `quic` feature:

```toml
[transport.quic]
bind_addr = "192.168.1.50:4433"
cert_path = "/etc/talos/cert.pem"
key_path = "/etc/talos/key.pem"
allowed_clients = [
  "sha256:<fingerprint of a client certificate>",
]
```

| Key | Meaning |
| --- | --- |
| `bind_addr` | Required. The address to listen on. Prefer the robot's own address; `0.0.0.0` listens on every interface. |
| `cert_path`, `key_path` | The agent's certificate and private key, PEM or DER. |
| `allowed_clients` | SHA-256 fingerprints of the client certificates with the `control` role. |
| `observe_clients` | SHA-256 fingerprints of the client certificates with the `observe` role. |
| `insecure` | `true` turns client authentication off. Default `false`. |

QUIC uses mutual TLS: the agent only accepts listed client certificates, and
clients only trust an agent they have pinned. If `cert_path` or `key_path` is
missing, or both client lists are empty, the agent refuses to start, even when
UDS is also configured. Restart the agent after changing any of these keys.

A fingerprint is 64 hex digits, with or without colons or a `sha256:` prefix. It
is the value `openssl x509 -in cert.pem -noout -fingerprint -sha256` prints.

### Client Roles

| Role | Can do |
| --- | --- |
| `observe` | List topics, nodes, poses and parameters; subscribe; read topic stats, endpoints, parameters, logger levels and the stop state; send the [software stop](../features/joint-control.md#software-stop). |
| `control` | Everything in `observe`, plus control sessions, joint commands, poses, setting parameters and logger levels, calling [allow-listed services](#services), and clearing the software stop. |

```toml
allowed_clients = ["sha256:<your workstation>"]
observe_clients = ["sha256:<a dashboard>"]
```

The agent refuses any other request from an `observe` client with an error. A
fingerprint in both lists is a config error. An `observe` client can still end
someone else's control session, because the software stop is open to everyone.

Clients on the Unix socket always have `control`; the socket's file permissions
decide who can connect. So does every client in [insecure mode](#insecure-mode).

### Set Up Certificates

1. On the robot, create the agent's certificate:

   ```bash
   talos-cli gen-cert --out /etc/talos
   ```

2. On each workstation, create a client certificate:

   ```bash
   talos-cli gen-cert --out ~/.config/talos
   ```

3. Put the client's fingerprint in the agent's `allowed_clients`, or in
   `observe_clients` if it should only watch, and start the agent. It logs its
   own fingerprint.
4. Put the agent's fingerprint in the client's `client.toml`, as shown below.

`gen-cert` writes `cert.pem` and `key.pem`, prints the fingerprint, and never
overwrites existing files. Keep `key.pem` on the machine that made it; only the
fingerprint has to be copied. Copy it over a channel you trust, such as SSH.

Without `talos-cli`, use OpenSSL:

```bash
(umask 077; openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
  -nodes -days 3650 -subj /CN=talos -keyout key.pem -out cert.pem)
openssl x509 -in cert.pem -noout -fingerprint -sha256
```

When the agent refuses a client certificate, both sides report its fingerprint.
Check that it is the client you expect before adding it to a list.

### QUIC Client Config

`talos-cli` and `talos-tui` read `~/.config/talos/client.toml`
(`$XDG_CONFIG_HOME/talos/client.toml` if that is set) when `--remote` is used.
`--client-config <path>` selects another file.

```toml
[quic]
cert_path = "cert.pem"
key_path = "key.pem"
server_fingerprints = [
  "sha256:<fingerprint of the agent certificate>",
]
```

| Key | Meaning |
| --- | --- |
| `cert_path`, `key_path` | The client's certificate and private key, PEM or DER. |
| `server_fingerprints` | SHA-256 fingerprints of the agents to trust. |
| `insecure` | `true` accepts any agent certificate. Default `false`. |

Relative paths are resolved against the directory of `client.toml`.

Every agent in `server_fingerprints` is trusted equally, so one listed robot
could impersonate another. Use a separate file per robot if that matters. A
fingerprint match ignores the certificate's name and expiry date.

### Insecure Mode

`insecure = true` on both sides needs no certificates. Anyone who can reach the
port can then read topics, set parameters and move joints, and can impersonate
the agent. Use it only on an isolated network. Each side's setting covers only
its own check: an insecure client still needs a listed certificate to reach an
authenticated agent. Both sides print a warning at startup.

`insecure` can't be combined with `allowed_clients`, `observe_clients` or
`server_fingerprints`.

## Dual Transport Config

UDS and QUIC can be enabled together:

```toml
[transport.uds]
socket_path = "/tmp/talos.sock"

[transport.quic]
bind_addr = "192.168.1.50:4433"
cert_path = "/etc/talos/cert.pem"
key_path = "/etc/talos/key.pem"
allowed_clients = ["sha256:<fingerprint of a client certificate>"]
```

At least one transport must be configured for the agent to serve clients.

## Topic Subscriptions

The agent subscribes to configured topics with compiled-in ROS 2 message types.
An optional `qos` field selects the
[QoS profile](../features/topic-observation.md#qos-profiles); when omitted it
defaults to `"default"` (Reliable, Volatile, KeepLast — depth inherited from
rclrs default).

```toml
[[subscriptions]]
topic = "/odom"
type = "nav_msgs/msg/Odometry"

[[subscriptions]]
topic = "/cmd_vel"
type = "geometry_msgs/msg/Twist"

[[subscriptions]]
topic = "/robot_description"
type = "std_msgs/msg/String"
qos = "transient_local"  # published once; also reaches agents and clients started later

[[subscriptions]]
topic = "/joint_states"
type = "sensor_msgs/msg/JointState"

[[subscriptions]]
topic = "/rosout"
type = "rcl_interfaces/msg/Log"

# Sensor topics: use sensor_data QoS (BestEffort, Volatile, KeepLast 5)
[[subscriptions]]
topic = "/scan"
type = "sensor_msgs/msg/LaserScan"
qos = "sensor_data"

[[subscriptions]]
topic = "/imu/data"
type = "sensor_msgs/msg/Imu"
qos = "sensor_data"

[[subscriptions]]
topic = "/pose"
type = "geometry_msgs/msg/PoseStamped"
```

Unknown message types are skipped by the agent.

### Expected Rates

`expected_hz` turns on a rate check for a topic. `rate_tolerance_pct` sets the
allowed deviation (default 10%):

```toml
[[subscriptions]]
topic = "/scan"
type = "sensor_msgs/msg/LaserScan"
qos = "sensor_data"
expected_hz = 10.0
rate_tolerance_pct = 20.0
max_gap_ms = 250
```

`max_gap_ms` is optional and needs `expected_hz`. The topic is reported out of
range when two messages arrive more than this many milliseconds apart, which
catches stutter that the average rate hides.

See [Rates](../features/topic-observation.md#rates) for how the status is
derived.

### Diagnostics

Add an empty `[diagnostics]` table to publish the status of every topic with an
`expected_hz` on `/diagnostics`, for `rqt_robot_monitor` and diagnostic
aggregators:

```toml
[diagnostics]
```

See [Diagnostics](../features/topic-observation.md#diagnostics).

## Joint Control

Joint control is optional:

```toml
[control]
method = "topic"
topic = "/joint_commands"
type = "sensor_msgs/msg/JointState"
# Optional. A control session lapses after this long without a heartbeat.
heartbeat_window_ms = 1000
# Optional. Latest positions here are published as the hold when a session ends
# or a client sends a software stop.
# Must be a [[subscriptions]] entry of type sensor_msgs/msg/JointState.
state_topic = "/joint_states"
```

Named poses are stored under `poses`:

```toml
[poses.home]
shoulder_pan = 0.0
shoulder_lift = -1.57
elbow = 1.57
```

If control is not configured, joint command requests return an error. With
control, commands need a live control session; see
[Joint Control](../features/joint-control.md#control-session). They also need a
`/robot_description` subscription with `qos = "transient_local"`, because the
agent refuses commands until it knows the
[joint limits](../features/joint-control.md#joint-limits).

## Services

Clients can only call services listed here; with no entries, every
`talos-cli call` is refused:

```toml
[services."/lights"]
type = "std_srvs/srv/SetBool"
# Optional. Keep the service callable while the software stop is latched.
allowed_while_stopped = true

[services."/reset_odometry"]
type = "std_srvs/srv/Trigger"
```

| Key | Meaning |
| --- | --- |
| `type` | Required. One of the types compiled into the agent: `std_srvs/srv/Empty`, `std_srvs/srv/SetBool`, `std_srvs/srv/Trigger` or `example_interfaces/srv/AddTwoInts`. A call to a service of any other type returns an error. |
| `allowed_while_stopped` | `true` lets clients call the service while the [software stop](../features/joint-control.md#software-stop) is latched. Default `false`. |

Calling a service needs the [`control` role](#client-roles), but no control
session: **service calls bypass the joint lease and the
[joint limits](../features/joint-control.md#joint-limits)**. If a listed service
moves the robot, its own node must keep that motion safe.
