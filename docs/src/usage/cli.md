# CLI

The CLI binary is named `talos-cli`.

## List Topics

```bash
talos-cli list-topics
```

This asks the agent for the current topic list and prints topic name, type,
publisher count, and subscriber count.

## List Nodes

```bash
talos-cli list-nodes
```

This asks the agent for discovered ROS 2 nodes and prints their names and
namespaces.

## Graph Export

```bash
talos-cli graph --dot > graph.dot
dot -Tsvg graph.dot > graph.svg
```

`graph --dot` prints the ROS graph as [Graphviz](https://graphviz.org/) DOT,
built from the same node data as `list-nodes`: nodes are boxes, topics are
ellipses, and edges run publisher → topic → subscriber. Services are not drawn.
`--dot` is required; it is the only format so far.

## Echo Topic Data

```bash
talos-cli echo /joint_states --count 5
```

`echo` subscribes to the requested topic before waiting for data. A count of
zero means unlimited output.

## Record Topics

```bash
talos-cli record /joint_states /scan -o out.mcap
```

`record` writes the topics to an [MCAP](https://mcap.dev/) file until Ctrl-C,
which finishes the file. Foxglove and the `mcap` CLI can open it. Recording
happens on the client, so nothing extra runs on the robot. Every topic must be in
the agent's `[[subscriptions]]`, and an existing output file is never
overwritten. If the connection drops, `record` finishes the file with what it
has and exits non-zero.

- Messages are JSON, converted as described under [JSON Output](#json-output).
  In particular, NaN and infinite floats are recorded as `null`.
- Log and publish time are both the message's stamp, or the client's receive
  time for unstamped types. Under simulated time the two clocks differ, so avoid
  mixing stamped and unstamped topics in one file.
- Each channel's JSON schema is inferred from the topic's first message. An
  array that is empty in that message is missing from the schema, but later
  elements are still recorded.
- The file is not compressed; `mcap compress` can do that afterwards.
- Frames the agent drops because the client fell behind are not in the file.

## Topic Rate

```bash
talos-cli hz /scan --duration 10
```

`hz` polls the agent's topic stats once a second and prints the rate,
bandwidth and header-stamp latency (`-` for unstamped types) of one topic:

```text
rate: 10.00 Hz  bandwidth: 11.3 KB/s  latency: 4.2 ms
```

The numbers are measured by the agent (see
[Topic Observation](../features/topic-observation.md#rates)), so the topic must
be in the agent's `[[subscriptions]]`. A `dropped: N` suffix appears once the
agent has dropped frames of the topic for this client. Without `--duration` it
runs until interrupted.

## Parameters

View and set ROS 2 parameters on any node in the graph. Pass the
fully-qualified node name (e.g. `/talos_agent`).

List a node's parameters with their current values:

```bash
talos-cli list-params /talos_agent
```

Get specific parameter values:

```bash
talos-cli get-param /talos_agent use_sim_time rate
```

`get-param` also prints what the node declares about each parameter: its range,
whether it is read-only, and its description, e.g.
`rate: 10 (integer) [[0, 100] step 5] - loop rate`.

Set a parameter (the value type is inferred — `true`/`false` for bool, integers,
floats, `[1, 2, 3]` for arrays, otherwise a string):

```bash
talos-cli set-param /talos_agent rate 50.0
```

`set-param` exits non-zero if the node rejects the change and prints the reason.
The agent reaches each node through the standard `rcl_interfaces` parameter
services, so the target node must be running.

## Service Calls

Call a ROS 2 service with a JSON request body:

```bash
talos-cli call /lights '{"data": true}'
talos-cli call /reset_odometry '{}'
```

The service must be listed under
[`[services]`](../configuration/agent-config.md#services) in the agent config, and
the client needs the [`control` role](../configuration/agent-config.md#client-roles).
`call` prints the response and exits non-zero if the agent refuses the call or it
fails. A response with `success: false` still exits zero. If the call times out,
the result is unknown: the service may still have run.

Service calls need no control session and are **not checked against the joint
limits**, even if the service moves the robot. A latched
[software stop](../features/joint-control.md#software-stop) refuses them unless the
config allows that service.

## Software Stop

```bash
talos-cli stop
talos-cli clear-stop
```

`stop` latches the agent's software stop, even while another client holds the
control session: the agent publishes a hold and refuses joint commands and
[service calls](#service-calls) not marked `allowed_while_stopped` until
`clear-stop`. It prints what the agent did and exits non-zero if the agent did
not confirm the latch, or latched but could not publish the hold. The message
says which. `clear-stop` causes no motion and restores no control session. It
needs the [`control` role](../configuration/agent-config.md#client-roles); `stop`
does not.

This is **not an e-stop**: it does nothing if the agent, the network or the
computer is down, and only affects joint commands and service calls sent through
Talos. See
[Limits Of The Software Stop](../features/joint-control.md#limits-of-the-software-stop).

## JSON Output

The global `--json` flag switches to machine-readable output for piping into
tools such as `jq`:

| Command | Output |
|---|---|
| `list-topics` | one array of `{name, type_name, publisher_count, subscriber_count}` |
| `list-nodes` | one array of `{name, namespace, publishers, subscribers, services}` |
| `list-params`, `get-param` | one array of `{name, type, value, description, read_only, range}` |
| `echo` | one `{topic, stamp: {sec, nanosec}, data}` object per line per message |
| `call` | the service response as one object |
| `hz` | one `{topic, rate_hz, bandwidth_bps, latency_ms, expected_hz, status, dropped}` object per line per second |

`set-param`, `graph`, `record`, `stop` and `clear-stop` ignore `--json`; errors still go to stderr
with a non-zero exit.

```bash
talos-cli --json echo /joint_states --count 1 | jq '.data.position'
```

Message data and parameter values are converted to plain JSON rather than
Talos' internal tagged form:

- messages become objects with fields in message order (the type name is
  dropped), and arrays and sequences become arrays;
- `uint8[]`/`byte[]` fields and byte-array parameters become base64 strings;
- NaN and infinite floats become `null`, as JSON has no representation for
  them, and so do unset parameters and a missing `latency_ms`.
## Logger Levels

Show a node's logger level, or set it by passing a level (`unset`, `debug`,
`info`, `warn`, `error` or `fatal`):

```bash
talos-cli log-level /talos_agent
talos-cli log-level /talos_agent debug
```

`--logger <name>` targets another logger, such as `rclcpp`, instead of the
node's own. See [Logger Levels](../features/node-introspection.md#logger-levels)
for what the node must enable.

## Socket Selection

The default transport is UDS:

```bash
talos-cli --socket /tmp/talos.sock list-topics
```

With the `quic` feature enabled, `--remote` selects QUIC:

```bash
talos-cli --remote 192.168.1.50:4433 list-topics
```

This needs a client certificate and a pinned agent; see
[Set Up Certificates](../configuration/agent-config.md#set-up-certificates).
`talos-cli gen-cert --out <dir>` creates the certificate, and `--client-config`
selects a config file other than `~/.config/talos/client.toml`.

`--socket` and `--remote` are mutually exclusive. If the binary was compiled
without QUIC support, `--remote` returns an error.
