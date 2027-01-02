# Protocol

The Talos protocol is defined in `talos-common`.

The `protocol` module owns schema and framing types: request/response enums,
topic data types, `DynValue`, stream headers, and the length-prefixed bincode
codec. The application-facing client API lives in `session`, while socket and
stream setup lives in `transport`.

Control messages use a four-byte big-endian length prefix followed by a
bincode-encoded payload. The codec is implemented around Tokio async I/O and is
used by both UDS and QUIC control paths.

## Version handshake

Before any `Request`, the client sends a `Hello { version, release }` frame,
using the same framing, and the agent answers with its own. On QUIC this is the
first exchange on the control stream. `version` is `PROTOCOL_VERSION` from
`talos_common::protocol::hello`; `release` is the crate version, for logs.
`Hello` sits outside the `Request`/`Response` enums so its encoding never
changes with them.

If the versions differ, the agent logs a warning and closes the connection
after sending its `Hello`, and the client fails with "agent speaks protocol N,
this client speaks M". An agent too old to send a `Hello` just closes the
connection, and the client says so. The TUI shows either in its header and keeps
reconnecting, so upgrading the agent recovers it. Each side gives the other five
seconds to send its `Hello`.

Bump `PROTOCOL_VERSION` whenever a change under `protocol/` alters the wire
encoding.

## Requests

Clients send `Request` values:

- `ListTopics`
- `ListNodes`
- `ListPoses`
- `Subscribe { topics }`
- `Unsubscribe { topics }`
- `StartControlSession`
- `ControlHeartbeat`
- `SetJointPosition { joint, position }` (needs a live control session)
- `ExecutePose { name }` (needs a live control session)
- `ListParameters { node }`
- `GetParameters { node, names }`
- `SetParameter { node, name, value }`
- `GetTopicStats`
- `GetTopicEndpoints { topic }`
- `GetLoggerLevel { node, logger }`
- `SetLoggerLevel { node, logger, level }`
- `Stop` (any client, no control session needed)
- `ClearStop`
- `GetStopState`
- `GetRole`
- `CallService { service, request }` (`request` is a JSON object; needs no control
  session)

Each request needs a [role](../configuration/agent-config.md#client-roles), given
by `Request::required_role`. The agent answers a request above the client's role
with `Error` and does not run it. `GetRole` tells a client its own role, which
can't change during a connection.

## Responses

The agent replies with `Response` values:

- `TopicList`
- `NodeList`
- `PoseList`
- `ControlSession { window_ms }`
- `Subscribed`
- `Unsubscribed`
- `TopicData`
- `Parameters { node, parameters }`
- `ParameterSet { node, name, successful, reason }`
- `Ok`
- `Error`
- `TopicStats` (list of `{ topic, rate_hz, bandwidth_bps, latency_ms, expected_hz, status, dropped }`; `dropped` counts frames lost for the requesting client)
- `TopicEndpoints { topic, publishers, subscribers }`. Each endpoint has its
  node, type and QoS (reliability, durability, history, deadline).
- `LoggerLevel { node, logger, level }`
- `LoggerLevelSet { node, logger, successful, reason }`
- `StopLatched { hold_published, detail }`, the reply to `Stop`
- `StopState { latched }`, the reply to `ClearStop` and `GetStopState`
- `Role` (`Observe` or `Control`), the reply to `GetRole`
- `ServiceResult { result }`, the reply to `CallService`. `result` is the service
  response as a [`DynValue`](#dynvalue).

The agent does not push the stop state; clients poll `GetStopState`. See
[Software Stop](../features/joint-control.md#software-stop).

The agent only calls [allow-listed services](../configuration/agent-config.md#services).
It waits up to 5 seconds for the service to appear and 10 seconds for its
response. After a response timeout the `Error` says the result is unknown: the
service may still have run.

UDS carries control responses and topic data on the same framed connection.
Because that connection carries data for multiple topics, UDS topic frames keep
the topic name and type in each `TopicData` response.

QUIC uses a bidirectional stream for control and server-initiated
unidirectional streams for topic data. A topic stream starts with a
`StreamHeader` containing the topic and type name, then carries `TopicFrame`
values with timestamp and data.

## DynValue

`DynValue` is the generic representation clients receive for ROS 2 message
payloads. It can represent:

- Booleans.
- Signed and unsigned integer primitives.
- `f32` and `f64`.
- Strings.
- Byte arrays.
- Arrays of other `DynValue` values.
- Structs with an ordered field list.

The agent handles typed ROS 2 subscriptions and conversions. Clients render or
print the resulting `DynValue` tree without knowing the original ROS 2 message
type at compile time.

To read a known field, use the accessors rather than matching the enum:

```rust
let frame_id = msg.get("header").and_then(|h| h.get("frame_id")).and_then(DynValue::as_str);
let first = msg.get("position").and_then(|p| p.get(0)).and_then(DynValue::as_f64);
```

`get` takes a field name for structs or an index for arrays. The scalar
accessors (`as_i32`, `as_f64`, `as_str`, …) match one variant exactly and never
convert between widths, so `as_i16()` on an `I32` is `None`. Use `is_number()`
when any numeric width will do.

## Frame Limits

Oversized frames are rejected by the codec. The default maximum frame size is
intended to protect the agent and clients from unbounded buffering.
