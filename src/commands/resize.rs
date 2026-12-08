use anyhow::Result;

use crate::daemon::protocol::{Request, Response, TermSize};
use crate::daemon::server::request;

pub async fn run(name: String, size: TermSize) -> Result<()> {
    match request(&Request::Resize { name, size }).await? {
        Response::Ok => Ok(()),
        Response::Error { message } => anyhow::bail!("{message}"),
        other => anyhow::bail!("Unexpected response: {other:?}"),
    }
}
