# Getting Started

Talos is a Cargo workspace with six crates:

- `talos-common`: protocol, config, transport, session, and URDF support.
- `talos-agent`: ROS 2 bridge process that runs on the robot.
- `talos-cli`: command-line client.
- `talos-tui`: terminal UI client.
- `talos-urdf`: renderer-agnostic URDF scene: kinematic tree, forward
  kinematics and primitive geometry.
- `talos-viewer`: standalone Slint 3D URDF viewer. A plain `cargo build`
  skips it; build it with `-p talos-viewer` (see [3D Viewer](usage/viewer.md)).

## Build Without ROS 2

The client crates and shared library do not require a ROS 2 environment:

```bash
cargo check -p talos-common -p talos-cli -p talos-tui
```

## Build Everything

The agent depends on `rclrs`. Install the Pixi environment — it provides the ROS
2 Lyrical runtime and the pre-generated Rust message bindings, which `ros-env`
picks up from `AMENT_PREFIX_PATH`. Then build inside it:

```bash
pixi install                 # one time
pixi run check               # or: pixi shell, then cargo check --workspace
```

> **Note:** The client crates build without ROS 2.
>
> **Known issue:** topics without a compiled-in converter go through `rclrs`'s
> `DynamicMessage` fallback, which still panics on primitive or string sequence
> fields (e.g. `sensor_msgs/PointCloud2`) on Lyrical. Topics with a compiled-in
> converter are unaffected.

## Enable QUIC

QUIC support is feature-gated:

```bash
cargo build --features quic
```

Without the `quic` feature, Talos builds UDS support only.

## Run The Agent

With no `--config` argument, the agent looks for `talos-agent.toml` in the
current directory. If the file is absent, it starts with default UDS transport
and no configured topic subscriptions.

```bash
talos-agent --config talos-agent.toml
```

## Run A Client

For local UDS access:

```bash
talos-cli list-topics
talos-cli echo /joint_states --count 5
talos-tui
```

For remote QUIC access, build with `--features quic`,
[set up certificates](configuration/agent-config.md#set-up-certificates) on both
machines, and pass `--remote`:

```bash
talos-cli --remote 192.168.1.50:4433 list-topics
talos-tui --remote 192.168.1.50:4433
```
