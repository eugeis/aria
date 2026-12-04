//! Protocol diagnostic: run the real TLS + device-auth exchange against a live
//! Google Cast device and dump the raw reply. Built with `--features diag`.
use std::net::SocketAddr;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("status");
    let addr_arg = args
        .iter()
        .find(|a| !matches!(a.as_str(), "status" | "play" | "stop"))
        .cloned()
        .unwrap_or_else(|| "192.168.11.81:8009".into());
    let addr: SocketAddr = addr_arg
        .parse()
        .expect("usage: cast_diag [status|play|stop] [ip:port]");
    match mode {
        "play" => println!("{}", aria_cast::diag::diagnose_play(addr).await),
        "stop" => println!("{}", aria_cast::diag::diagnose_stop(addr).await),
        _ => println!("{}", aria_cast::diag::diagnose_status(addr).await),
    }
}
