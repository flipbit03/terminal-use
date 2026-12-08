use anyhow::Result;

use crate::daemon::protocol::{Request, Response};
use crate::daemon::server::request;

pub async fn run(name: String) -> Result<()> {
    match request(&Request::Kill { name }).await? {
        Response::Ok => Ok(()),
        Response::Error { message } => anyhow::bail!("{message}"),
        other => anyhow::bail!("Unexpected response: {other:?}"),
    }
}
