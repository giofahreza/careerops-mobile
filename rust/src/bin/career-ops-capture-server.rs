use std::{error::Error, net::SocketAddr};

use career_ops_server::{
    capture::{capture_receiver_app, ensure_capture_token},
    data_root::DataRoots,
    origin_guard::is_loopback_host,
};
use tokio::{net::TcpListener, net::lookup_host};

struct Flags {
    port: u16,
    host: String,
    eval: bool,
    help: bool,
}

fn parse_args(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Flags, String> {
    let mut flags = Flags {
        port: 7788,
        host: "127.0.0.1".into(),
        eval: true,
        help: false,
    };
    let mut args = args.peekable();
    while let Some(argument) = args.next() {
        let value = argument.to_string_lossy();
        if value == "--help" || value == "-h" {
            flags.help = true;
        } else if value == "--no-eval" {
            flags.eval = false;
        } else if value == "--port" {
            let port = args.next().ok_or("--port needs a value")?;
            flags.port = port
                .to_string_lossy()
                .parse()
                .map_err(|_| "--port must be a valid TCP port")?;
        } else if let Some(port) = value.strip_prefix("--port=") {
            flags.port = port
                .parse()
                .map_err(|_| "--port must be a valid TCP port")?;
        } else if value == "--host" {
            flags.host = args
                .next()
                .ok_or("--host needs a value")?
                .to_string_lossy()
                .into_owned();
        } else if let Some(host) = value.strip_prefix("--host=") {
            flags.host = host.to_owned();
        }
    }
    Ok(flags)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let flags = parse_args(std::env::args_os().skip(1)).map_err(std::io::Error::other)?;
    if flags.help {
        println!(
            "career-ops-capture-server — localhost receiver for the browser extension\n\n\
             Usage: career-ops-capture-server [options]\n\n\
             --port <n>     Port to listen on (default: 7788)\n\
             --host <addr>  Interface to bind (default: 127.0.0.1)\n\
             --no-eval      Ignore evaluate:true\n\
             --help\n\n\
             CAREER_OPS_CAPTURE_EVAL=off disables evaluation.\n\
             CAREER_OPS_CAPTURE_ALLOW_NETWORK=1 permits a non-loopback bind.\n\
             The token is stored in data/.capture-token."
        );
        return Ok(());
    }
    if std::env::var("CAREER_OPS_CAPTURE_ALLOW_NETWORK").as_deref() != Ok("1")
        && !is_loopback_host(&flags.host)
    {
        return Err(format!(
            "capture-server: refusing to bind {}. Bind to loopback or set CAREER_OPS_CAPTURE_ALLOW_NETWORK=1.",
            flags.host
        )
        .into());
    }
    let roots = DataRoots::from_env()?;
    let token = ensure_capture_token(&roots.data_root)?;
    let eval_enabled = flags.eval
        && !std::env::var("CAREER_OPS_CAPTURE_EVAL")
            .unwrap_or_default()
            .eq_ignore_ascii_case("off");
    let mut addresses = lookup_host((flags.host.as_str(), flags.port)).await?;
    let address: SocketAddr = addresses
        .next()
        .ok_or_else(|| format!("could not resolve capture bind host {:?}", flags.host))?;
    let listener = TcpListener::bind(address).await?;
    eprintln!(
        "career-ops Rust capture receiver listening on http://{}",
        listener.local_addr()?
    );
    eprintln!("data root: {}", roots.data_root.display());
    eprintln!(
        "evaluation: {}",
        if eval_enabled { "enabled" } else { "disabled" }
    );
    eprintln!("capture token: {token}");
    axum::serve(
        listener,
        capture_receiver_app(roots.data_root, token, eval_enabled),
    )
    .await?;
    Ok(())
}
