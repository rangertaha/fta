//! The Prometheus endpoint reflects API calls, outcomes and vault state.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use fta_core::Nanos;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
use fta_rpc::auth::Bearer;
use fta_server::config::Config;
use fta_server::daemon;
use fta_testkit::{ManualClock, MemKvStore};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn scrape(addr: std::net::SocketAddr, path: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    buf
}

#[test]
fn metrics_endpoint() {
    fta_server::runtime::run(async {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            instance: "test".into(),
            data_dir: tmp.path().join("data"),
            socket_path: tmp.path().join("ftad.sock"),
            owner: "alice".into(),
            vault_kdf: fta_engine::vault::Kdf {
                m_kib: 64,
                t: 1,
                p: 1,
            },
            listen: None,
            metrics: Some("127.0.0.1:0".into()),
            sandbox: fta_server::sandbox::Policy::BestEffort,
        };
        let clock = Arc::new(ManualClock::new(Nanos::from_secs(1_800_000_000).unwrap()));
        let running = daemon::start_with(cfg.clone(), clock, Arc::new(MemKvStore::default()))
            .await
            .unwrap();
        let addr = running.metrics_addr().unwrap();

        let ch = fta_rpc::uds::connect(&cfg.socket_path).await.unwrap();
        let mut principals = PrincipalServiceClient::new(ch.clone());
        principals.who_am_i(pb::WhoAmIRequest {}).await.unwrap();
        principals.who_am_i(pb::WhoAmIRequest {}).await.unwrap();
        let token = principals
            .add(pb::AddPrincipalRequest {
                name: "bot".into(),
                kind: pb::PrincipalKind::Ai as i32,
                roles: vec!["viewer".into()],
                owner: "alice".into(),
            })
            .await
            .unwrap()
            .into_inner()
            .token;
        let mut bot = PrincipalServiceClient::with_interceptor(
            ch.clone(),
            Bearer::new(Some(&token)).unwrap(),
        );
        assert!(bot.list(pb::ListPrincipalsRequest {}).await.is_err());

        let text = scrape(addr, "/metrics").await;
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!(
            text.contains("fta_requests_total{op=\"whoami\",outcome=\"allowed\"} 2"),
            "{text}"
        );
        assert!(text.contains("fta_requests_total{op=\"principal.list\",outcome=\"denied\"} 1"));
        assert!(text.contains("fta_requests_total{op=\"principal.add\",outcome=\"allowed\"} 1"));
        assert!(text.contains("fta_vault_sealed 1"));
        assert!(text.contains(&format!(
            "fta_build_info{{version=\"{}\"}} 1",
            fta_server::VERSION
        )));

        VaultServiceClient::new(ch)
            .init(pb::VaultInitRequest {
                seal: Some(pb::vault_init_request::Seal::Shamir(pb::ShamirSeal {
                    shares: 3,
                    threshold: 2,
                })),
            })
            .await
            .unwrap();
        assert!(
            scrape(addr, "/metrics")
                .await
                .contains("fta_vault_sealed 0")
        );
        assert!(scrape(addr, "/other").await.starts_with("HTTP/1.1 404"));

        running.shutdown();
        running.wait().await.unwrap();
    })
    .unwrap();
}
