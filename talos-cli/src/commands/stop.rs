use std::time::Duration;

use talos_common::protocol::messages::{Request, Response};
use talos_common::session::ProtocolClient;

/// A hung agent must not look like a stop that is still on its way.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Latch the agent's software stop. Fails if the hold was not published.
pub async fn stop<C: ProtocolClient>(client: &mut C) -> Result<(), Box<dyn std::error::Error>> {
    match reply(client, Request::Stop).await? {
        Response::StopLatched {
            hold_published: true,
            detail,
        } => {
            println!("software stop latched; {detail}");
            Ok(())
        }
        Response::StopLatched { detail, .. } => {
            Err(format!("software stop latched, but {detail}").into())
        }
        Response::Error(e) => Err(format!("software stop not latched: {e}").into()),
        _ => Err("unexpected response; software stop NOT confirmed".into()),
    }
}

/// Clear the software stop. Causes no motion and restores no control session.
pub async fn clear<C: ProtocolClient>(client: &mut C) -> Result<(), Box<dyn std::error::Error>> {
    match reply(client, Request::ClearStop).await? {
        Response::StopState { latched: false } => {
            println!("software stop cleared; joint commands need a new control session");
            Ok(())
        }
        Response::Error(e) => Err(e.into()),
        _ => Err("unexpected response; clear NOT confirmed".into()),
    }
}

async fn reply<C: ProtocolClient>(
    client: &mut C,
    request: Request,
) -> Result<Response, Box<dyn std::error::Error>> {
    match tokio::time::timeout(REPLY_TIMEOUT, client.request(request)).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(e)) => Err(format!("NOT confirmed by the agent: {e}").into()),
        Err(_) => {
            Err(format!("NOT confirmed by the agent: no reply within {REPLY_TIMEOUT:?}").into())
        }
    }
}
