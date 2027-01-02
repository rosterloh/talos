# Open Questions

## Security

QUIC connections are authenticated with mutual TLS and pinned certificates; see
[QUIC Config](../configuration/agent-config.md#quic-config). Still open:

- Are two [client roles](../configuration/agent-config.md#client-roles) enough?
  There are no per-topic permissions: an `observe` client can read every topic
  and parameter.
- Should `allowed_clients` and `observe_clients` be reloadable? Revoking a client
  or changing its role needs an agent restart today.

## Dynamic Message Support

Should Talos continue adding compiled-in conversions for common message types,
or should it support generic ROS 2 message introspection?

Compiled-in conversions are simple and predictable. Generic conversion would
cover more systems but adds complexity around type discovery, field traversal,
and compatibility.

## Services And Actions

Clients can call [allow-listed services](../configuration/agent-config.md#services)
of a few compiled-in types from the CLI. Still open:

- Which service types should be compiled in next? rclrs has no dynamic service
  client, so each one needs code in the agent.
- Should the TUI call services?
- Is action proxying worth it? It would expand the protocol and UI model
  significantly.

## Documentation Versioning

The current plan is `main`/latest documentation only. If Talos starts shipping
stable releases with incompatible behavior, versioned docs may become useful.

## Rustdoc Publishing

Rustdoc should remain separate from this book. The open question is whether CI
should also publish Rustdoc under a stable path, such as `/api/`, next to the
mdBook output.
