# Joint Control

Talos can display joint state and send joint commands when the agent is
configured for control.

## Joint Data

The Joints tab combines two sources:

- `/robot_description`, containing URDF XML.
- `/joint_states`, containing live joint positions, velocities, and efforts.

The URDF parser extracts non-fixed joints, parent and child links, joint type,
and limits. Live joint state data is merged onto those definitions.

## Display

The TUI shows each joint with current state and limit context. For joints with
limits, the detail pane displays the current position relative to the allowed
range.

If the URDF cannot be parsed, the Joints tab reports the error instead of
silently hiding the problem.

## Commands

When `[control]` is configured, clients can send:

- `SetJointPosition { joint, position }`
- `ExecutePose { name }`

The agent publishes command messages to the configured control topic. If control
is not configured, the agent returns an error for command requests.

## Control Session

Commands need a live control session, a heartbeat lease held by one connection
at a time:

1. The client sends `StartControlSession`. The agent replies
   `ControlSession { window_ms }`, or an error if another client holds the
   lease or no joint state has arrived on `state_topic` yet (the agent could
   not hold the joints, so it does not grant control).
2. The client sends `ControlHeartbeat` well inside `window_ms`; the TUI sends
   four per window. Commands without a live session, or from a client other
   than the owner, are refused with an error naming the reason.
3. The lease ends when heartbeats stop for `window_ms`, or at once when the
   owner disconnects. The agent then publishes a **hold**: the latest
   positions from `state_topic`, on the control topic, so the controller stays
   where the joints are. It logs the hold, and the owner's next control request
   reports it. If the latest joint state is older than the window, the agent
   does not publish stale positions; it logs an error and reports
   `hold NOT published` instead.

A second client is refused, not handed control, while the lease is live. Once
the lease ends, any client may start a session.

The session is the connection: there is no session id on the wire, so a
reconnecting client starts a new session. There is no explicit release; the
TUI keeps its lease, once taken, until it disconnects.

### Limits

This is a software deadman only. A hold proves the agent published a command,
not that the robot stopped. If the agent itself dies, no hold is published, so
crash safety still needs a command timeout in the downstream controller and a
hardware e-stop. On a shared network the lease only means something once QUIC
clients are authenticated
([talos#35](https://github.com/rosterloh/talos/issues/35)); until then any host
that reaches the QUIC port can take an idle lease.

## Pose Presets

Pose presets are configured in TOML under `[poses.<name>]`. The TUI displays
available poses and can request execution by name.
