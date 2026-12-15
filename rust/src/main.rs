use std::error::Error;

use career_ops_server::{app_with_roots, config::ServerConfig, data_root::DataRoots};
use tokio::net::{TcpListener, lookup_host};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new("--career-ops-jd-pdf-worker"))
    {
        return career_ops_server::run_jd_pdf_worker();
    }
    let config = ServerConfig::from_env()?;
    let roots = DataRoots::from_env();
    if let Some(host) = config.explicit_host.as_deref() {
        eprintln!(
            "career-ops server: explicit host {host:?} overrides the default bind; the request guard still applies"
        );
        if !config.policy.allows_non_loopback_hosts() {
            eprintln!(
                "career-ops server: CAREER_OPS_WEB_ALLOWED_HOSTS names no non-loopback client host; a network bind may reject named clients and accept spoofed loopback Host headers"
            );
        }
    }
    let listener = match config.explicit_host.as_deref() {
        Some(host) => {
            let mut addresses = lookup_host((host, config.port)).await?;
            let address = addresses
                .next()
                .ok_or_else(|| format!("could not resolve server bind host {host:?}"))?;
            TcpListener::bind(address).await?
        }
        None => TcpListener::bind(config.addr).await?,
    };
    eprintln!(
        "career-ops Rust REST server listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(listener, app_with_roots(config.policy, roots)).await?;
    Ok(())
}
