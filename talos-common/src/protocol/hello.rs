//! Version handshake: each side sends one [`Hello`] frame before anything else.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::codec::{from_slice, to_vec};
use crate::error::Error;

/// Wire protocol version. Bump it whenever a change under `protocol/` alters
/// the encoding of `Request`, `Response` or the stream frames.
pub const PROTOCOL_VERSION: u16 = 1;

/// Larger than any real `Hello`; a bigger length means the peer isn't speaking it.
const MAX_HELLO_SIZE: usize = 1024;

/// First frame on every connection (UDS, or the QUIC control stream), sent by
/// the client and answered by the agent. Kept out of `Request`/`Response` so
/// its encoding never shifts with them: don't change its fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    /// Sender's crate release, for logs.
    pub release: String,
}

impl Hello {
    pub fn current() -> Self {
        Self {
            version: PROTOCOL_VERSION,
            release: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

async fn write_hello<W: AsyncWrite + Unpin>(w: &mut W) -> Result<(), Error> {
    let payload = to_vec(&Hello::current())?;
    w.write_u32(payload.len() as u32).await?;
    w.write_all(&payload).await?;
    w.flush().await?;
    Ok(())
}

// Reads exactly one frame, so the stream can be wrapped in a codec afterwards.
async fn read_hello<R: AsyncRead + Unpin>(r: &mut R) -> Result<Hello, Error> {
    let len = r.read_u32().await? as usize;
    if len > MAX_HELLO_SIZE {
        return Err(Error::Handshake(format!(
            "first frame is {len} bytes, not a protocol Hello"
        )));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    from_slice(&buf).map_err(|e| Error::Handshake(format!("invalid Hello frame: {e}")))
}

/// Client side: send our `Hello`, read the agent's, and fail on a version mismatch.
pub async fn client_handshake<R, W>(r: &mut R, w: &mut W) -> Result<Hello, Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    write_hello(w).await?;
    let agent = read_hello(r).await.map_err(|e| match e {
        Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Error::Handshake(
            format!(
                "agent closed the connection without a Hello; it likely predates protocol {PROTOCOL_VERSION}"
            ),
        ),
        e => e,
    })?;
    if agent.version != PROTOCOL_VERSION {
        return Err(Error::ProtocolMismatch {
            agent: agent.version,
            client: PROTOCOL_VERSION,
        });
    }
    Ok(agent)
}

/// Agent side: read the client's `Hello`, always answer with ours (so the
/// client can report the mismatch), then fail if the versions differ.
pub async fn agent_handshake<R, W>(r: &mut R, w: &mut W) -> Result<Hello, Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let client = read_hello(r).await?;
    write_hello(w).await?;
    if client.version != PROTOCOL_VERSION {
        return Err(Error::ProtocolMismatch {
            agent: PROTOCOL_VERSION,
            client: client.version,
        });
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn matching_versions_complete_the_handshake() {
        let (mut c, mut a) = tokio::io::duplex(1024);
        let agent = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(&mut a);
            agent_handshake(&mut r, &mut w).await
        });
        let (mut r, mut w) = tokio::io::split(&mut c);
        assert_eq!(
            client_handshake(&mut r, &mut w).await.unwrap(),
            Hello::current()
        );
        assert_eq!(agent.await.unwrap().unwrap(), Hello::current());
    }

    #[tokio::test]
    async fn client_reports_a_version_mismatch() {
        let (mut c, mut a) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let _ = read_hello(&mut a).await;
            let payload = to_vec(&Hello {
                version: PROTOCOL_VERSION + 1,
                release: "9.9.9".into(),
            })
            .unwrap();
            a.write_u32(payload.len() as u32).await.unwrap();
            a.write_all(&payload).await.unwrap();
        });
        let (mut r, mut w) = tokio::io::split(&mut c);
        let err = client_handshake(&mut r, &mut w).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "agent speaks protocol {}, this client speaks {PROTOCOL_VERSION}",
                PROTOCOL_VERSION + 1
            )
        );
    }

    #[tokio::test]
    async fn agent_rejects_a_client_that_skips_the_hello() {
        let (mut c, mut a) = tokio::io::duplex(1024);
        let payload = to_vec(&crate::protocol::messages::Request::ListTopics).unwrap();
        c.write_u32(payload.len() as u32).await.unwrap();
        c.write_all(&payload).await.unwrap();
        let (mut r, mut w) = tokio::io::split(&mut a);
        assert!(matches!(
            agent_handshake(&mut r, &mut w).await,
            Err(Error::Handshake(_))
        ));
    }
}
