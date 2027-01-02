# 3D Viewer

`talos-viewer` is a Slint-based 3D view of a URDF robot, in the spirit of
RViz's robot model display. It loads a URDF from a file or from an agent's
`/robot_description`, and animates the model from `/joint_states`.

```bash
cargo run -p talos-viewer                      # bundled demo arm
cargo run -p talos-viewer -- path/to/robot.urdf
cargo run -p talos-viewer -- --socket /tmp/talos.sock   # live robot over UDS
cargo run -p talos-viewer -- --remote 192.168.1.50:4433 # live robot over QUIC
```

A plain `cargo build` skips the viewer, so the robot build does not compile
the GUI stack; `-p talos-viewer` (as above) builds it.

## Live mode

`--socket` (UDS) and `--remote host:port` (QUIC) connect to a running agent,
the same options the CLI offers. `--client-config` points at the client TOML
whose `[transport.quic]` section configures `--remote` (default:
`~/.config/talos/client.toml`). `--remote` needs the `quic` feature:
`cargo build -p talos-viewer --features quic`.

In live mode the viewer:

- subscribes to `/robot_description` and `/joint_states`,
- builds the model from the description the agent publishes,
- poses the model from each `/joint_states` message, matching joints by name:
  message order does not matter, and unknown joint names change no pose.

The sliders are read-only: the viewer observes and never publishes joint
commands. A status line reports the connection state. If `/joint_states`
stops for more than two seconds the pose is marked stale, and a disconnect is
reported the same way; the viewer reconnects automatically every two seconds.

Drag in the viewport to orbit and scroll to zoom. The view is Z-up, matching
ROS. It needs a GPU adapter through wgpu; on a machine without one, set
`SLINT_WGPU_CPU=1` to allow a software adapter such as lavapipe.

## Crates

- **`talos-urdf`**: renderer-agnostic core with no GPU, windowing or ROS 2
  dependency. It parses the URDF into a kinematic tree, computes link poses
  from joint positions keyed by joint name (as in `sensor_msgs/JointState`,
  including mimic joints), and tessellates box, cylinder and sphere visuals.
  Another frontend, such as Dioxus, can reuse it.
- **`talos-viewer`**: draws the scene with wgpu 30 into an offscreen texture,
  shown in Slint 1.19 through `unstable-wgpu-30` and
  `slint::Image::try_from(wgpu::Texture)`. The live session reuses
  `talos-common`'s `ProtocolClient`, so the viewer needs no ROS 2 installation.

## Limitations

- Mesh visuals (`package://` STL, DAE, OBJ) are skipped with a warning.
- Capsules are drawn as cylinders.
- Translucent material colours are drawn opaque.
- Revolute and prismatic joints whose limits are equal, missing or too large
  for a slider stay fixed and get no slider. Continuous joints get a −π…π
  slider.- Floating, planar and spherical joints stay at their origin.
- The render and window tests need a GPU adapter (and, for the window test,
  a display), so they are ignored by default; run them with
  `cargo test -p talos-viewer -- --ignored`.