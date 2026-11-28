//! `sandbox-probe`: an agent that tries to escape the sandbox's network isolation and prints what
//! happened (to its log, which ftad keeps in the run directory). It never trades.
//!
//! Parameter `port`: a TCP port on the host's 127.0.0.1 to try (tests open a listener there).

use fta_agent::core::Bar;
use fta_agent::{Ctx, Strategy};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

fn reachable(addr: &str) -> bool {
    addr.parse::<SocketAddr>()
        .is_ok_and(|a| TcpStream::connect_timeout(&a, Duration::from_millis(500)).is_ok())
}

struct Probe;

impl Strategy for Probe {
    fn on_start(&mut self, ctx: &mut Ctx) {
        let port = ctx.param_usize("port", 9);
        let local = reachable(&format!("127.0.0.1:{port}"));
        let external = reachable("1.1.1.1:443");
        let verdict = |open: bool| if open { "OPEN" } else { "blocked" };
        eprintln!(
            "probe local={} external={}",
            verdict(local),
            verdict(external)
        );
    }

    fn on_bar(&mut self, _ctx: &mut Ctx, _bar: &Bar) {}
}

fn main() -> anyhow::Result<()> {
    fta_agent::run("sandbox-probe", |_| Probe)
}
