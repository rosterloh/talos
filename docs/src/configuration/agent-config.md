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
bind_addr = "0.0.0.0:4433"
# cert_path = "/path/to/cert.der"
# key_path = "/path/to/key.der"
```

If `cert_path` and `key_path` are omitted, the agent generates a self-signed
certificate at startup.

## Dual Transport Config

UDS and QUIC can be enabled together:

```toml
[transport.uds]
socket_path = "/tmp/talos.sock"

[transport.quic]
bind_addr = "0.0.0.0:4433"
```

At least one transport must be configured for the agent to serve clients.

## Topic Subscriptions

The agent subscribes to configured topics with compiled-in ROS 2 message types.
An optional `qos` field selects the QoS profile; when omitted it defaults to
`"default"` (Reliable, Volatile, KeepLast — depth inherited from rclrs default).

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
# Optional. Latest positions here are published as the hold when a session
# ends. Must be a [[subscriptions]] entry of type sensor_msgs/msg/JointState.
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
[Joint Control](../features/joint-control.md#control-session).
