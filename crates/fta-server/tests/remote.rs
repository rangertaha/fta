//! Remote access over mTLS: setup, certificate identities, remote unseal, refusal cases and
//! immediate revocation. Uses the system clock (TLS validates certificates against real time).

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::remote_service_client::RemoteServiceClient;
use fta_rpc::api::v1::secret_service_client::SecretServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
use fta_rpc::tls::ClientTls;
use fta_rpc::tonic::Code;
use fta_server::clock::SystemClock;
use fta_server::config::Config;
use fta_server::daemon;
use fta_spi::ports::Clock;
use fta_testkit::MemKvStore;
use std::path::Path;
use std::sync::Arc;

fn config(root: &Path, listen: Option<&str>) -> Config {
    Config {
        instance: "test".into(),
        data_dir: root.join("data"),
        socket_path: root.join("ftad.sock"),
        owner: "alice".into(),
        vault_kdf: fta_engine::vault::Kdf {
            m_kib: 64,
            t: 1,
            p: 1,
        },
        listen: listen.map(str::to_owned),
        metrics: None,
        sandbox: fta_server::sandbox::Policy::BestEffort,
    }
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    fta_server::runtime::run(f).unwrap();
}

fn tls(bundle: &pb::IssueCertResponse, server_name: &str) -> ClientTls {
    ClientTls {
        ca_pem: bundle.ca_pem.clone(),
        cert_pem: bundle.cert_pem.clone(),
        key_pem: bundle.key_pem.clone(),
        server_name: server_name.into(),
    }
}

async fn whoami(addr: &str, t: &ClientTls) -> Result<pb::WhoAmIResponse, fta_rpc::tonic::Status> {
    let ch = fta_rpc::tls::connect(addr, t)
        .await
        .map_err(|e| fta_rpc::tonic::Status::unavailable(e.to_string()))?;
    PrincipalServiceClient::new(ch)
        .who_am_i(pb::WhoAmIRequest {})
        .await
        .map(|r| r.into_inner())
}

#[test]
fn mtls_remote_access() {
    run(async {
        let tmp = tempfile::tempdir().unwrap();
        let kv = Arc::new(MemKvStore::default());
        let clock = Arc::new(SystemClock::default());

        // Local setup over the Unix socket: vault, remote PKI, principals, client certificates.
        let cfg = config(tmp.path(), None);
        let running = daemon::start_with(cfg.clone(), clock.clone(), kv.clone())
            .await
            .unwrap();
        assert!(
            running.remote_addr().is_none(),
            "no --listen: no remote listener"
        );
        let ch = fta_rpc::uds::connect(&cfg.socket_path).await.unwrap();
        let mut vault = VaultServiceClient::new(ch.clone());
        let mut remote = RemoteServiceClient::new(ch.clone());
        let mut principals = PrincipalServiceClient::new(ch.clone());
        let shares = vault
            .init(pb::VaultInitRequest {
                seal: Some(pb::vault_init_request::Seal::Shamir(pb::ShamirSeal {
                    shares: 3,
                    threshold: 2,
                })),
            })
            .await
            .unwrap()
            .into_inner()
            .shares;
        let init = remote
            .init(pb::RemoteInitRequest {
                names: vec!["localhost".into(), "127.0.0.1".into()],
            })
            .await
            .unwrap()
            .into_inner();
        assert!(init.ca_pem.contains("BEGIN CERTIFICATE"));
        assert_eq!(
            remote
                .init(pb::RemoteInitRequest::default())
                .await
                .unwrap_err()
                .code(),
            Code::AlreadyExists
        );
        let key_mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(cfg.data_dir.join("tls/server.key"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(key_mode & 0o777, 0o600);
        principals
            .add(pb::AddPrincipalRequest {
                name: "bot".into(),
                kind: pb::PrincipalKind::Ai as i32,
                roles: vec!["operator".into()],
                owner: "alice".into(),
            })
            .await
            .unwrap();
        let alice = remote
            .issue(pb::IssueCertRequest {
                principal: "alice".into(),
            })
            .await
            .unwrap()
            .into_inner();
        let bot = remote
            .issue(pb::IssueCertRequest {
                principal: "bot".into(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            remote
                .issue(pb::IssueCertRequest {
                    principal: "ghost".into()
                })
                .await
                .unwrap_err()
                .code(),
            Code::NotFound
        );
        let listed = remote
            .list(pb::ListCertsRequest {})
            .await
            .unwrap()
            .into_inner()
            .certs;
        assert_eq!(listed.len(), 2);
        running.shutdown();
        running.wait().await.unwrap();

        // Restart with the remote listener. The vault comes up sealed.
        let cfg = config(tmp.path(), Some("127.0.0.1:0"));
        let running = daemon::start_with(cfg.clone(), clock.clone(), kv.clone())
            .await
            .unwrap();
        let addr = running.remote_addr().unwrap().to_string();

        // Certificate identities.
        let me = whoami(&addr, &tls(&alice, "localhost")).await.unwrap();
        assert_eq!(
            (
                me.principal.unwrap().name.as_str(),
                me.authenticated_by.as_str()
            ),
            ("alice", "certificate")
        );
        assert_eq!(
            whoami(&addr, &tls(&bot, "127.0.0.1"))
                .await
                .unwrap()
                .principal
                .unwrap()
                .name,
            "bot"
        );

        // Remote unseal (the reason the server key lives on disk): a sealed server is reachable.
        let ch = fta_rpc::tls::connect(&addr, &tls(&alice, "localhost"))
            .await
            .unwrap();
        let mut rvault = VaultServiceClient::new(ch.clone());
        assert!(
            rvault
                .status(pb::VaultStatusRequest {})
                .await
                .unwrap()
                .into_inner()
                .sealed
        );
        for s in [&shares[0], &shares[1]] {
            rvault
                .unseal(pb::VaultUnsealRequest {
                    key: Some(pb::vault_unseal_request::Key::Share(s.clone())),
                })
                .await
                .unwrap();
        }
        assert!(
            !rvault
                .status(pb::VaultStatusRequest {})
                .await
                .unwrap()
                .into_inner()
                .sealed
        );
        SecretServiceClient::new(ch)
            .put(pb::PutSecretRequest {
                path: "broker/x".into(),
                value: b"v".to_vec(),
            })
            .await
            .unwrap();

        // The AI is still an AI remotely.
        let bch = fta_rpc::tls::connect(&addr, &tls(&bot, "localhost"))
            .await
            .unwrap();
        let denied = SecretServiceClient::new(bch)
            .get(pb::GetSecretRequest {
                path: "broker/x".into(),
                version: 0,
            })
            .await
            .unwrap_err();
        assert_eq!(denied.code(), Code::PermissionDenied);

        // Refusals: a foreign CA's client cert, and a wrong server name.
        let now = clock.now();
        let foreign_ca = fta_server::pki::new_ca("evil", now).unwrap();
        let foreign = fta_server::pki::Ca::load("evil", &foreign_ca.key)
            .unwrap()
            .issue_client("alice", now)
            .unwrap();
        let forged = ClientTls {
            ca_pem: alice.ca_pem.clone(),
            cert_pem: foreign.cert,
            key_pem: foreign.key,
            server_name: "localhost".into(),
        };
        assert!(
            whoami(&addr, &forged).await.is_err(),
            "a client certificate from another CA must be refused"
        );
        assert!(
            whoami(&addr, &tls(&alice, "ftad.example.com"))
                .await
                .is_err(),
            "the server name must match"
        );

        // Revocation is immediate.
        let mut local_remote =
            RemoteServiceClient::new(fta_rpc::uds::connect(&cfg.socket_path).await.unwrap());
        local_remote
            .revoke(pb::RevokeCertRequest {
                fingerprint: bot.fingerprint.clone(),
            })
            .await
            .unwrap();
        let err = whoami(&addr, &tls(&bot, "localhost")).await.unwrap_err();
        assert_eq!(err.code(), Code::Unauthenticated, "{err:?}");
        assert!(
            whoami(&addr, &tls(&alice, "localhost")).await.is_ok(),
            "other certificates unaffected"
        );

        running.shutdown();
        running.wait().await.unwrap();
    });
}
