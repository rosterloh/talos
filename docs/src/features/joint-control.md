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

## Joint Limits

The agent checks every joint command and pose against the latest URDF from
`/robot_description` before publishing it. It refuses a bad command and never
clamps it; the error names the joint, the value and the allowed range. (The TUI
clamps its own input first, so a TUI user normally sees a clamp, not an error.)

| Joint in the URDF | Accepted positions |
| --- | --- |
| Revolute or prismatic with limits | `lower` to `upper`, both included |
| Revolute or prismatic without usable limits | none |
| Continuous | any finite value |
| Fixed, floating, planar, or not in the URDF | none |

- NaN and infinity are always refused.
- Limits are usable when both are finite and `lower` is less than `upper`.
- A pose is all or nothing: if one joint fails, nothing is published.
- With no URDF, every command is refused. Subscribe `/robot_description` with
  `qos = "transient_local"`: it is normally published once, so an agent that
  starts later misses it with any other profile.
- A new URDF replaces the old limits at once. If it can't be parsed, the agent
  logs a warning and refuses every command until a valid one arrives; it does
  not fall back to the old limits.

The hold that ends a [control session](#control-session) or follows a
[software stop](#software-stop) is not checked. It
repeats measured positions, and a joint can sit slightly outside its limits.
Blocking the hold would leave the controller chasing the last command.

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

### What This Does Not Cover

[Service calls](../configuration/agent-config.md#services) bypass both the
control session and the joint limits. A service that moves the robot can do so
while another client holds the lease.

Joint limits cover position only. A target inside the limits can still be a
large step, so speed and effort limits stay with the downstream controller.

The control session is a software deadman only. A hold proves the agent published a command,
not that the robot stopped. If the agent itself dies, no hold is published, so
crash safety still needs a command timeout in the downstream controller and a
hardware e-stop. Any client with the
[`control` role](../configuration/agent-config.md#client-roles) can take an idle
lease. With `insecure = true`, any host that reaches the QUIC port can.

## Software Stop

Any connected client can send `Stop`, with either role and with or without the
control session. The agent then:

1. latches the stop and ends any control session;
2. publishes the hold described above, also when there was no session;
3. refuses `SetJointPosition`, `ExecutePose`, `ControlHeartbeat` and
   `StartControlSession` from every client until `ClearStop`;
4. refuses `CallService` too, unless the service is marked
   [`allowed_while_stopped`](../configuration/agent-config.md#services).

The latch takes effect before the hold is published, so no command from the old
session can follow the hold. The same goes for a service call still waiting for
its service to appear: it is refused, not sent. **A service call already sent is
not cancelled**, and the service may keep running after the stop.

The reply is `StopLatched { hold_published, detail }`. It says what the agent
did, not that the robot stopped. The agent latches even if it can't publish the
hold, and `detail` says why: `[control]` is not configured, no joint state has
arrived, or the latest one is older than `heartbeat_window_ms`. It never holds
old positions, because that could move the robot back to them. Sending `Stop`
again publishes the hold again, so it retries one that failed.

`ClearStop` publishes nothing and gives nobody their session back: a client has
to start a new one. It makes motion possible again, so it needs the
[`control` role](../configuration/agent-config.md#client-roles). The stop belongs
to the agent, not to the client that sent it, so it outlasts that client's
connection.

Clients read the state with `GetStopState`. The [TUI](../usage/tui.md#software-stop)
shows it on every tab, and the [CLI](../usage/cli.md#software-stop) has `stop`
and `clear-stop`.

### Limits Of The Software Stop

**The software stop is not an e-stop.** The robot still needs a hardware e-stop.

- It does nothing if the agent, the network or the computer is down.
- It only affects joint commands and service calls sent through Talos. Other
  ROS 2 nodes can still move the robot, also on the same control topic, and are
  not told about it.
- It works by publishing a hold. Whether the robot stops depends on the
  downstream controller. Check for measured motion, not for the reply.
- **Restarting the agent clears it.** The latch is only kept in memory.
- It does not cancel a service call already sent, or block services marked
  `allowed_while_stopped`.
- It does not block other requests, such as `SetParameter`.

## Pose Presets

Pose presets are configured in TOML under `[poses.<name>]`. The TUI displays
available poses and can request execution by name. A pose is checked against the
[joint limits](#joint-limits) when it is executed, not when the config loads.
