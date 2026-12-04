//! Protocol diagnostic: run the real TLS + device-auth exchange against a live
//! Google Cast device and dump the raw reply. Built with `--features diag`.
use std::net::SocketAddr;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let addr: SocketAddr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "192.168.11.81:8009".into())
        .parse()
        .expect("usage: cast_diag [ip:port]");
    println!("{}", aria_cast::diag::diagnose(addr).await);
}
