# 3D Viewer

`talos-viewer` is an early, Slint-based 3D view of a URDF, in the spirit of
RViz's robot model display. It is standalone for now: it loads a URDF file and
lets you drive the joints with sliders. It does not connect to an agent yet.

```bash
cargo run -p talos-viewer                      # bundled demo arm
cargo run -p talos-viewer -- path/to/robot.urdf
cargo run -p talos-viewer -- --package-path ~/ws/src path/to/robot.urdf
```

A plain `cargo build` skips the viewer, so the robot build does not compile
the GUI stack; `-p talos-viewer` (as above) builds it.

Drag in the viewport to orbit and scroll to zoom. The view is Z-up, matching
ROS. It needs a GPU adapter through wgpu; on a machine without one, set
`SLINT_WGPU_CPU=1` to allow a software adapter such as lavapipe.

## Meshes

STL (binary and ASCII) and OBJ visuals are read from local disk. The mesh
`scale`, mirrored ones included, and the visual's origin are applied. A mesh
filename can be:

- `package://<pkg>/<file>`: read from `<DIR>/<pkg>/<file>`, where `<DIR>` is a
  `--package-path`. Give the directory that holds the package directories, not
  the package itself. Repeat the option to search several directories; the
  first one holding `<pkg>` is used. There is no ROS environment lookup, and
  the directory must be named after the package.
- `file:///absolute/path`, or a plain absolute path.
- A path relative to the URDF file.

A `package://` URI that leaves its package directory, through `..` or a
symlink, is rejected. `colcon build --symlink-install` creates such symlinks,
so point `--package-path` at the source directory in that case.

A mesh that is missing, broken, unsupported, over 64 MiB or over 2 million
triangles is skipped with a warning naming the file, and the rest of the robot
is drawn. Collision geometry is never drawn in its place.

DAE (COLLADA) meshes are not supported yet: the `mesh-loader` crate puts some
DAE parts in the wrong place, so its DAE support is switched off. This affects
many common robots, including Universal Robots (UR) and Franka arms, whose
visual meshes are DAE: those links are missing from the view.

## Crates

- **`talos-urdf`**: renderer-agnostic core with no GPU, windowing or ROS 2
  dependency. It parses the URDF into a kinematic tree, computes link poses
  from joint positions keyed by joint name (as in `sensor_msgs/JointState`,
  including mimic joints), and tessellates box, cylinder and sphere visuals.
  Another frontend, such as Dioxus, can reuse it.
- **`talos-viewer`**: draws the scene with wgpu 30 into an offscreen texture,
  shown in Slint 1.19 through `unstable-wgpu-30` and
  `slint::Image::try_from(wgpu::Texture)`.

## Limitations

- DAE mesh visuals are skipped with a warning (see [Meshes](#meshes)).
- Mesh files must be on this machine; the agent does not serve them yet.
- Colours and textures stored in mesh files are ignored; the URDF material is
  used.
- Capsules are drawn as cylinders.
- Translucent material colours are drawn opaque.
- Revolute and prismatic joints whose limits are equal, missing or too large
  for a slider stay fixed and get no slider. Continuous joints get a −π…π
  slider.- Floating, planar and spherical joints stay at their origin.
- The render test needs a GPU adapter, so it is ignored by default; run it
  with `cargo test -p talos-viewer -- --ignored`.
- No live data: wiring `/robot_description` and `/joint_states` from an agent
  session is the next step.
