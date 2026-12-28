# Transports

Talos supports two transports: Unix domain sockets and QUIC.

The `transport` module owns endpoint, listener, connection, and certificate
plumbing. It does not own the request/response schema, and it is not the normal
API used by CLI or TUI application code. Client applications use the
`ProtocolClient` session API, which hides whether the underlying connection is
UDS or QUIC.

## Unix Domain Sockets

UDS is the default local transport. It is appropriate when the client and agent
run on the same machine or inside an environment where the Unix socket path is
shared.

The default socket path is:

```text
/tmp/talos.sock
```

When the agent starts, it creates the socket listener. If a stale socket file is
left behind from an earlier run, the UDS transport removes it before binding.

## QUIC

QUIC is for remote observation and control across a network. It is built with
`quinn` and is enabled with the Cargo `quic` feature.

```bash
cargo build --features quic
```

There is no implicit QUIC listener: `bind_addr` must be set in the agent config.

QUIC uses one bidirectional control stream and server-initiated unidirectional
streams for topic data. This gives each topic independent stream flow control
and avoids mixing all topic data into one stream.

## Security Posture

QUIC uses mutual TLS. The agent requires a client certificate and checks its
fingerprint against `allowed_clients` and `observe_clients`. The client checks the agent's certificate
against pinned fingerprints. Both sides verify the handshake
signature, which proves that the peer holds the certificate's private key.
Without credentials, the agent does not start and the client does not connect,
unless `insecure = true` is set.

In TLS 1.3 the client finishes its handshake before the agent has checked the
client certificate, so a refused client sees the connection close during the
`Hello` exchange.

The list also gives the client its
[role](../configuration/agent-config.md#client-roles), which the agent checks on
every request before it runs.
See [QUIC Config](../configuration/agent-config.md#quic-config) for setup.

UDS has no authentication of its own; access is governed by the socket file, and
every client has the `control` role.

## Choosing A Transport

Use UDS for local development and single-machine workflows. Use QUIC when the
agent runs on a robot and the client runs on a separate developer machine.
