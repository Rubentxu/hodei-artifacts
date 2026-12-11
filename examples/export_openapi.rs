//! Export the partial served catalog to stdout without a second catalog.

use std::io::{self, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = hodei_artifacts_api::openapi::export_api_doc()?;
    io::stdout().lock().write_all(&bytes)?;
    Ok(())
}
