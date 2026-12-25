use stuntstack::{Config, serve};
use std::{net::SocketAddr, path::PathBuf, process::exit};

const USAGE: &str = "Usage: stuntstack [--host 127.0.0.1] [--port 4566] [--data-dir ./data] [--seed FILE] [--allow-origin URL]...

  --host          Address to listen on. The emulator does not check credentials,
                  so anything other than 127.0.0.1 exposes it to your network.
  --port          Port to listen on
  --data-dir      Where buckets and objects are kept between runs
  --seed          JSON file of resources to create at startup if missing
  --allow-origin  Extra browser origin to accept (localhost is always accepted)";

fn fail(message: &str) -> ! {
    eprintln!("{message}\n\n{USAGE}");
    exit(2)
}

#[tokio::main]
async fn main() {
    let (mut host, mut port) = ("127.0.0.1".to_string(), 4566u16);
    let mut config = Config { data_dir: PathBuf::from("data"), seed: None, allow_origins: vec![] };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("{USAGE}");
            return;
        }
        let Some(value) = args.next() else { fail(&format!("{arg} needs a value")) };
        match arg.as_str() {
            "--host" => host = value,
            "--port" => port = value.parse().unwrap_or_else(|_| fail("--port must be a number")),
            "--data-dir" => config.data_dir = value.into(),
            "--seed" => config.seed = Some(value.into()),
            "--allow-origin" => config.allow_origins.push(value),
            _ => fail(&format!("Unknown option {arg}")),
        }
    }
    let Ok(ip) = host.parse() else { fail("--host must be an IP address") };
    if let Err(e) = serve(SocketAddr::new(ip, port), config).await {
        eprintln!("Could not run: {e}");
        exit(1);
    }
}
