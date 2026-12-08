use anyhow::Result;

use crate::daemon::protocol::{Request, Response};
use crate::daemon::server::request;

pub async fn run(name: String, text: String) -> Result<()> {
    match request(&Request::Paste { name, text }).await? {
        Response::Ok => Ok(()),
        Response::Error { message } => anyhow::bail!("{message}"),
        other => anyhow::bail!("Unexpected response: {other:?}"),
    }
}
